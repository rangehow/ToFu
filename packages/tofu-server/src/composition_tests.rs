use super::*;
use crate::logging::LogLevel;

fn test_config() -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: std::env::temp_dir().join("tofu-server-composition-static"),
        data_dir: std::env::temp_dir().join("tofu-server-composition-data"),
        index_file: std::env::temp_dir().join("tofu-server-composition-index.html"),
        storage: None,
        log_level: LogLevel::Info,
    }
}

#[test]
fn unconfigured_composition_mounts_native_routes_and_fails_closed() {
    let composition = compose(test_config()).unwrap();
    assert_eq!(composition.storage_mode, StorageMode::Unconfigured);
    assert!(!composition.conversation_sse);
    let report = composition.boot_report();
    let json = report.to_json();
    assert_eq!(json["pythonProxy"], "disabled");
    assert_eq!(json["nativeRoutes"]["mounted"], true);
    assert_eq!(json["conversationSse"]["mounted"], false);
    assert_eq!(json["push"]["wakeHub"], true);
    assert_eq!(json["push"]["socketDoor"], true);
    assert_eq!(json["execution"]["available"], true);
    assert_eq!(json["execution"]["owner"], "native-core");
    assert_eq!(json["engine"]["available"], false);
    assert_eq!(json["engine"]["owner"], "tofu-core-rs");
    assert_eq!(json["manager"]["kind"], "external-supervisor");
    assert_eq!(json["manager"]["restartSupported"], false);
    assert_eq!(json["lifecycle"], "starting");
}

#[test]
fn discover_resident_control_attaches_when_live_and_ignores_stale_without_api_role() {
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
    };

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_config();
    cfg.data_dir = tmp.path().to_path_buf();

    // Missing file -> None.
    assert!(discover_resident_control(&cfg, None).unwrap().is_none());

    // Stale/dead file -> None.
    let state_path = tmp
        .path()
        .join(crate::execution_host::engine::EXECUTION_SERVICE_STATE_NAME);
    std::fs::write(
        &state_path,
        json!({
            "format": "tofu.execution-service/v1",
            "serviceId": "stale-svc",
            "state": "ready",
            "pid": 999_999,
            "processStartTime": 1,
            "commandControl": {
                "format": "tofu.execution-command-control/v1",
                "serviceId": "stale-svc",
                "token": "tok",
                "host": "127.0.0.1",
                "port": 1
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(discover_resident_control(&cfg, None).unwrap().is_none());

    // Live healthy resident server -> attaches even without TOFU_PROCESS_ROLE=api.
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server = CommandControlServer::start_with_token(
        "live-svc",
        "live-tok",
        handler.clone(),
        Some(registry),
    )
    .unwrap();
    let ep = server.endpoint().clone();
    handler.bind_endpoint(ep.clone());
    let mut state = json!({
        "format": "tofu.execution-service/v1",
        "serviceId": ep.service_id,
        "state": "ready",
        "commandControl": ep.to_json(),
        "pid": std::process::id(),
    });
    #[cfg(target_os = "linux")]
    {
        if let Some(started) =
            tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
        {
            state["processStartTime"] = json!(started);
        }
    }
    std::fs::write(&state_path, state.to_string()).unwrap();
    assert_eq!(
        discover_resident_control(&cfg, None).unwrap(),
        Some(state_path)
    );

    // An explicit manager binding still owns the attachment while its
    // record is temporarily absent, even with another live record nearby.
    let managed = tmp.path().join("manager/data/execution-service.json");
    assert_eq!(
        discover_resident_control(&cfg, Some(managed.clone())).unwrap(),
        Some(managed)
    );
    let relative = PathBuf::from("execution-service.json");
    assert_eq!(
        discover_resident_control(&cfg, Some(relative.clone())),
        Err(ConfigError::InvalidExecutionStatePath(relative))
    );

    server.close();
}

#[tokio::test]
async fn active_owner_enumeration_and_timer_sweeps_isolate_multiple_owners() {
    use std::sync::Mutex;
    use tofu_front_host::routes::{ApiStoragePort, RouteStorageError};

    struct MultiOwnerStore {
        users: Value,
        queried_timer_owners: Mutex<Vec<u64>>,
        saw_admin_scope: Mutex<bool>,
        failing_owner: Option<u64>,
    }

    impl ApiStoragePort for MultiOwnerStore {
        fn query(
            &self,
            operation: &str,
            payload: &serde_json::Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "tenant.user.list" => {
                    if payload.contains_key(tofu_contracts::account_read::ADMIN_USER_SCOPE_FIELD) {
                        *self.saw_admin_scope.lock().unwrap() = true;
                    }
                    Ok(self.users.clone())
                }
                "timer.index.list" | "timer.list" => {
                    let owner = payload.get("user_id").and_then(Value::as_u64).unwrap_or(0);
                    self.queried_timer_owners.lock().unwrap().push(owner);
                    if self.failing_owner == Some(owner) {
                        return Err(RouteStorageError::new(
                            "database_unavailable",
                            "simulated per-owner failure",
                            true,
                            None,
                            None,
                        ));
                    }
                    Ok(json!([]))
                }
                _ => Ok(json!([])),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &serde_json::Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    // 1. Multi-owner enumeration preserves primary owner first, deduplicates,
    //    and includes every active owner in the directory.
    let store = Arc::new(MultiOwnerStore {
        users: json!([
            {"id": "u-1", "owner_user_id": 1, "status": "active"},
            {"id": "u-2", "owner_user_id": 22, "status": "active"},
            {"id": "u-3", "owner_user_id": 33, "status": "active"},
            {"id": "u-dup", "owner_user_id": 22, "status": "active"},
            {"id": "u-zero", "owner_user_id": 0, "status": "active"},
        ]),
        queried_timer_owners: Mutex::new(Vec::new()),
        saw_admin_scope: Mutex::new(false),
        failing_owner: Some(22),
    });
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let owners = enumerate_active_owners(&routes, Some(1), true).await;
    assert_eq!(owners, vec![1, 22, 33]);
    assert!(*store.saw_admin_scope.lock().unwrap());

    // 2. Per-owner timer sweeps visit EVERY active owner with explicit owner_id
    //    isolation: a failure on owner 22 never prevents owner 33 from running.
    let errors = Mutex::new(Vec::<(u64, String)>::new());
    let (horizon, had_error) =
        advance_due_timers_for_owners(&routes, &owners, &|| false, &|owner, code| {
            errors.lock().unwrap().push((owner, code.to_owned()));
        })
        .await;
    assert!(had_error);
    assert!(horizon.is_some());
    let visited = store.queried_timer_owners.lock().unwrap().clone();
    assert!(visited.contains(&1));
    assert!(visited.contains(&22));
    assert!(visited.contains(&33));
    assert!(errors
        .lock()
        .unwrap()
        .iter()
        .any(|(owner, code)| *owner == 22 && code == "database_unavailable"));

    // 3. Single-user fallback when directory returns empty / unsupported.
    let empty_store = Arc::new(MultiOwnerStore {
        users: json!([]),
        queried_timer_owners: Mutex::new(Vec::new()),
        saw_admin_scope: Mutex::new(false),
        failing_owner: None,
    });
    let single_routes =
        NativeRoutes::with_store(Arc::clone(&empty_store) as Arc<dyn ApiStoragePort>);
    assert_eq!(
        enumerate_active_owners(&single_routes, Some(7), false).await,
        vec![7]
    );
}

#[test]
fn media_provider_tenant_aligns_with_personal_and_enterprise_contracts() {
    use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};

    // Omitted, null, empty, and whitespace-only tenants normalize to "" (never "default").
    for ctx in [
        json!({}),
        json!({"_conversationExecutionIdentity": {"principal": {"tenant_id": null}}}),
        json!({"_conversationExecutionIdentity": {"principal": {"tenant_id": ""}}}),
        json!({"_conversationExecutionIdentity": {"principal": {"tenant_id": "   "}}}),
    ] {
        assert_eq!(
            resolve_media_provider_tenant_id(&ctx, 1, "conv-1", None),
            Ok(String::new()),
            "ctx={ctx}"
        );
    }

    // Personal TofuDB (`principal.tenant_id = "1"` from storage partition, `_workingFactsScope.tenant = null`).
    let personal_tofudb = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": "1"}},
        "_turnPrincipalTenantId": "1",
        ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
    });
    assert_eq!(
        resolve_media_provider_tenant_id(&personal_tofudb, 1, "conv-1", Some(1)),
        Ok(String::new())
    );

    // Explicit multi-user tenant matching storage partition stays "1".
    let enterprise_partition = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": "1"}},
        "_turnPrincipalTenantId": "1",
        ATTEMPT_SCOPE: capture_attempt_scope(1, Some("1"), "conv-1"),
    });
    assert_eq!(
        resolve_media_provider_tenant_id(&enterprise_partition, 1, "conv-1", Some(1)),
        Ok("1".to_owned())
    );

    // Explicit named tenant trims surrounding whitespace.
    let named = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": "  acme  "}},
        "_turnPrincipalTenantId": "acme",
        ATTEMPT_SCOPE: capture_attempt_scope(1, Some("acme"), "conv-1"),
    });
    assert_eq!(
        resolve_media_provider_tenant_id(&named, 1, "conv-1", Some(1)),
        Ok("acme".to_owned())
    );

    // Conflicting scope vs principal tenant fails closed.
    let mismatch = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": "acme"}},
        "_turnPrincipalTenantId": "acme",
        ATTEMPT_SCOPE: capture_attempt_scope(1, Some("beta"), "conv-1"),
    });
    assert!(resolve_media_provider_tenant_id(&mismatch, 1, "conv-1", Some(1)).is_err());

    let null_vs_non_partition = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": "2"}},
        "_turnPrincipalTenantId": "2",
        ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
    });
    assert!(
        resolve_media_provider_tenant_id(&null_vs_non_partition, 1, "conv-1", Some(1)).is_err()
    );

    // Conflicting envelope vs `_turnPrincipalTenantId` and non-string values fail closed.
    let envelope_vs_turn = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": "acme"}},
        "_turnPrincipalTenantId": "beta",
    });
    assert!(resolve_media_provider_tenant_id(&envelope_vs_turn, 1, "conv-1", None).is_err());

    let null_envelope_vs_turn = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": null}},
        "_turnPrincipalTenantId": "beta",
    });
    assert!(resolve_media_provider_tenant_id(&null_envelope_vs_turn, 1, "conv-1", None).is_err());

    let non_string = json!({
        "_conversationExecutionIdentity": {"principal": {"tenant_id": 42}},
    });
    assert!(resolve_media_provider_tenant_id(&non_string, 1, "conv-1", None).is_err());

    // Legacy/non-envelope context honors `_turnPrincipalTenantId` and ignores unreserved keys.
    let legacy = json!({
        "_turnPrincipalTenantId": " acme ",
        "tenantId": "spoofed",
    });
    assert_eq!(
        resolve_media_provider_tenant_id(&legacy, 1, "conv-1", None),
        Ok("acme".to_owned())
    );

    let unreserved_only = json!({
        "tenantId": "spoofed",
        "tenant_id": "spoofed",
    });
    assert_eq!(
        resolve_media_provider_tenant_id(&unreserved_only, 1, "conv-1", Some(1)),
        Ok(String::new())
    );
}
