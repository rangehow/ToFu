use super::*;
use std::sync::atomic::AtomicUsize;
use tofu_resource_fabric::supply::{
    SupplyHealthLedger, SupplyHealthStatus, SUPPLY_HEALTH_NAMESPACE,
};

#[test]
fn parse_credential_supply_id_preserves_local_cli_vendor_and_account() {
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:antigravity:c1:"),
        Some(("local_cli:antigravity", "c1", ""))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2:"),
        Some(("openai", "c2", ""))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:oauth_codex:shared:acct-1"),
        Some(("oauth_codex", "shared", "acct-1"))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("opencode:gpt-free"),
        None
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:antigravity"),
        None
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred::c1:"),
        None
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:local_cli::c1:"),
        None
    );
}

#[tokio::test]
async fn persist_owner_supply_quota_exhausted_retries_cas_and_preserves_siblings() {
    struct ConflictOnceStore {
        record: Mutex<Option<(u64, Value)>>,
        fail_first_put: AtomicBool,
        fail_reads: AtomicBool,
        put_attempts: AtomicUsize,
        now_ms: i64,
    }

    impl ApiStoragePort for ConflictOnceStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if self.fail_reads.load(Ordering::SeqCst) {
                return Err(RouteStorageError::new(
                    "database_unavailable",
                    "boom",
                    true,
                    None,
                    None,
                ));
            }
            assert_eq!(operation, "record.get");
            assert_eq!(payload["namespace"], SUPPLY_HEALTH_NAMESPACE);
            assert_eq!(payload["user_id"], 7);
            if let Some((ver, val)) = self.record.lock().unwrap().clone() {
                Ok(json!({
                    "namespace": SUPPLY_HEALTH_NAMESPACE,
                    "key": payload["key"],
                    "value": val,
                    "version": ver,
                }))
            } else {
                Ok(Value::Null)
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "record.put");
            assert!(command_id.is_some());
            self.put_attempts.fetch_add(1, Ordering::SeqCst);
            let mut guard = self.record.lock().unwrap();
            if self.fail_first_put.swap(false, Ordering::SeqCst) {
                let mut concurrent = SupplyHealthLedger::default();
                concurrent.record_quota_exhausted_until(
                    SupplyHealthLedger::credential_supply_id("other", "cred_other", ""),
                    "concurrent",
                    Some(self.now_ms + 120_000),
                    self.now_ms,
                );
                *guard = Some((1, serde_json::to_value(&concurrent).unwrap()));
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "stale version",
                    true,
                    None,
                    None,
                ));
            }
            let current = guard.as_ref().map_or(0, |(v, _)| *v);
            assert_eq!(payload["expected_version"].as_u64(), Some(current));
            *guard = Some((current + 1, payload["value"].clone()));
            Ok(json!({ "ok": true, "version": current + 1 }))
        }
    }

    let now_ms = 1_800_000_000_000_i64;
    let raw_store = Arc::new(ConflictOnceStore {
        record: Mutex::new(None),
        fail_first_put: AtomicBool::new(true),
        fail_reads: AtomicBool::new(false),
        put_attempts: AtomicUsize::new(0),
        now_ms,
    });
    let store: Arc<dyn ApiStoragePort> = raw_store.clone();

    persist_owner_supply_quota_exhausted(&store, 0, "cred:a:b:", "x", None, now_ms).await;
    persist_owner_supply_quota_exhausted(&store, -1, "cred:a:b:", "x", None, now_ms).await;
    persist_owner_supply_quota_exhausted(&store, 7, "   ", "x", None, now_ms).await;
    assert_eq!(raw_store.put_attempts.load(Ordering::SeqCst), 0);

    let target_id = SupplyHealthLedger::credential_supply_id("prov_a", "cred_a", "");
    persist_owner_supply_quota_exhausted(&store, 7, &target_id, "insufficient_quota", None, now_ms)
        .await;
    assert_eq!(raw_store.put_attempts.load(Ordering::SeqCst), 2);
    let (ver, val) = raw_store.record.lock().unwrap().clone().unwrap();
    assert_eq!(ver, 2);
    let ledger: SupplyHealthLedger = serde_json::from_value(val).unwrap();
    assert_eq!(
        ledger.entries[&target_id].status,
        SupplyHealthStatus::Exhausted
    );
    assert!(ledger
        .entries
        .contains_key(&SupplyHealthLedger::credential_supply_id(
            "other",
            "cred_other",
            ""
        )));

    raw_store.fail_reads.store(true, Ordering::SeqCst);
    persist_owner_supply_quota_exhausted(&store, 7, "cred:c:d:", "x", None, now_ms).await;
    assert_eq!(raw_store.put_attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn clone_for_background_preserves_wake_broker_without_registering_duplicate_listeners() {
    struct NoopStore;
    impl ApiStoragePort for NoopStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({ "ok": true }))
        }
    }

    let store: Arc<dyn ApiStoragePort> = Arc::new(NoopStore);
    let broker = ConversationWakeBroker::new();
    let attached_before = WAKE_BROKER_LISTENER_ATTACHMENTS.load(Ordering::SeqCst);
    let routes = NativeRoutes::with_store(Arc::clone(&store)).with_wake_broker(Arc::clone(&broker));
    assert!(routes.has_wake_broker());
    let attached_after_primary = WAKE_BROKER_LISTENER_ATTACHMENTS.load(Ordering::SeqCst);
    assert!(
        attached_after_primary > attached_before,
        "primary with_wake_broker should attach one scope listener"
    );

    let sub = broker.subscribe(42, "c-bg", "owner:42", "client-bg", 1);
    let mut last_bg = None;
    for _ in 0..5 {
        let bg = routes.clone_for_background(Arc::clone(&store), PathBuf::from("/tmp/noop"), None);
        assert!(bg.has_wake_broker());
        last_bg = Some(bg);
    }
    assert_eq!(
        WAKE_BROKER_LISTENER_ATTACHMENTS.load(Ordering::SeqCst),
        attached_after_primary,
        "clone_for_background must copy the wake broker without registering duplicate scope listeners"
    );
    last_bg
        .as_ref()
        .expect("bg clone")
        .notify_conv_changed(42, "c-bg", None, false);
    assert!(
        sub.wait(std::time::Duration::from_millis(100)).await,
        "cloned background routes must wake subscribers on the shared wake broker"
    );
}
