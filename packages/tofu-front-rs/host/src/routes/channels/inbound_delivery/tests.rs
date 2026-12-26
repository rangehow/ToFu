use super::*;
use std::sync::Mutex;
use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};

struct ChannelTurnStore {
    bound_tenant: Option<u64>,
    settings: Value,
    commands: Mutex<Vec<(String, Map<String, Value>)>>,
}

impl ApiStoragePort for ChannelTurnStore {
    fn bound_tenant_id(&self) -> Option<u64> {
        self.bound_tenant
    }

    fn query(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "conversation.get" => Ok(json!({
                "metadata": { "rev": 3, "settings": self.settings }
            })),
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.commands
            .lock()
            .unwrap()
            .push((operation.to_owned(), payload.clone()));
        Ok(json!({
            "turn": { "turnId": "t-1" },
            "attempt": { "attemptId": "a-1" }
        }))
    }
}

#[tokio::test]
async fn admit_channel_turn_strips_forged_working_facts_scope_and_stamps_after_capture() {
    let forged = capture_attempt_scope(999, Some("spoofed"), "other-conv");
    let mut raw = Map::new();
    raw.insert("model".into(), json!("mock-model"));
    raw.insert(ATTEMPT_SCOPE.into(), forged.clone());
    let captured = capture_execution_identity(
        identity_contract(),
        &raw,
        7,
        "user",
        "channel.owner.7",
        Some("1"),
        &["chat".to_owned()],
        CapabilityIssuance::None,
    )
    .expect("capture_execution_identity");
    assert!(
        !captured.contains_key(ATTEMPT_SCOPE),
        "capture_execution_identity must strip client-supplied {ATTEMPT_SCOPE}"
    );

    let tmp = tempfile::tempdir().unwrap();
    for (mode, bound_tenant, expected_tenant, is_human) in [
        (crate::auth_mode::AuthMode::Open, Some(1_u64), None, true),
        (crate::auth_mode::AuthMode::Open, None, None, true),
        (crate::auth_mode::AuthMode::Open, Some(1_u64), None, false),
        (
            crate::auth_mode::AuthMode::MultiUser,
            Some(1_u64),
            Some("1"),
            true,
        ),
        (
            crate::auth_mode::AuthMode::MultiUser,
            Some(1_u64),
            Some("1"),
            false,
        ),
    ] {
        let store = Arc::new(ChannelTurnStore {
            bound_tenant,
            settings: json!({
                "model": "mock-model",
                ATTEMPT_SCOPE: forged,
            }),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(tmp.path())
            .with_auth_mode_provider(Arc::new(move || crate::auth_mode::AuthModeState {
                mode,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));
        let outcome = admit_channel_turn(
            &routes,
            7,
            "conv-chan-1",
            AdmitTurnRequest {
                command_id: format!("cmd-{is_human}"),
                text: "hello".into(),
                reply_quotes: Vec::new(),
                origin: json!({ "channel": "telegram" }),
                is_human,
            },
        )
        .await
        .expect("admit_channel_turn");
        assert!(matches!(outcome, AdmitOutcome::Started { .. }));

        let commands = store.commands.lock().unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].0, "turn.create_pair");
        let config = commands[0].1["config"].as_object().expect("config object");
        assert_eq!(
            config.get(ATTEMPT_SCOPE),
            Some(&capture_attempt_scope(7, expected_tenant, "conv-chan-1")),
            "bound_tenant={bound_tenant:?} is_human={is_human}"
        );
    }
}

#[tokio::test]
async fn admit_channel_turn_strips_forged_coordinator_scope_and_aligns_personal_tenant() {
    use crate::auth_mode::{AuthMode, AuthModeState};
    use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_SCOPE;

    let forged = json!({
        "owner": 999,
        "projectPath": "/tmp/spoofed",
        "coordinatorId": "coordinator-spoofed",
        "bindingRevision": 99,
    });
    let mut raw = Map::new();
    raw.insert("model".into(), json!("mock-model"));
    raw.insert(COORDINATOR_SCOPE.into(), forged.clone());
    let captured = capture_execution_identity(
        identity_contract(),
        &raw,
        7,
        "user",
        "channel.owner.7",
        Some("1"),
        &["chat".to_owned()],
        CapabilityIssuance::None,
    )
    .expect("capture_execution_identity");
    assert!(
        !captured.contains_key(COORDINATOR_SCOPE),
        "capture_execution_identity must strip client-supplied {COORDINATOR_SCOPE}"
    );

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let project_dir = tmp.path().join("project-coord");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_path = project_dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let binding_key = format!("7:{}", sha256_hex(project_path.as_bytes()));
    let expected_scope = json!({
        "owner": 7,
        "projectPath": project_path,
        "coordinatorId": "conv-coord",
        "bindingRevision": 3,
    });

    struct ScopedChannelStore {
        bound_sqlite_owner: Option<u64>,
        bound_tenant: Option<u64>,
        settings: Value,
        binding_key: Option<String>,
        project_path: String,
        commands: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl ApiStoragePort for ScopedChannelStore {
        fn bound_sqlite_owner(&self) -> Option<u64> {
            self.bound_sqlite_owner
        }

        fn bound_tenant_id(&self) -> Option<u64> {
            self.bound_tenant
        }

        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => Ok(json!({
                    "metadata": { "rev": 2, "settings": self.settings }
                })),
                "record.get"
                    if self.binding_key.as_deref().is_some()
                        && payload.get("namespace").and_then(Value::as_str)
                            == Some("project.coordination.binding.v1")
                        && payload.get("key").and_then(Value::as_str)
                            == self.binding_key.as_deref() =>
                {
                    Ok(json!({
                        "version": 3,
                        "value": {
                            "user_id": 7,
                            "projectPath": self.project_path,
                            "conversationId": "conv-coord",
                            "availability": "available",
                        }
                    }))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            Ok(json!({
                "turn": { "turnId": "t-1" },
                "attempt": { "attemptId": "a-1" }
            }))
        }
    }

    let mode_provider = |mode: AuthMode| {
        Arc::new(move || AuthModeState {
            mode,
            since: 0.0,
            set_by: "test".into(),
            source: "test",
        })
    };

    // 1. Unbound conversation: forged `_coordinatorReportScope` is stripped for both human and non-human.
    for is_human in [true, false] {
        let store = Arc::new(ScopedChannelStore {
            bound_sqlite_owner: None,
            bound_tenant: Some(1),
            settings: json!({
                "model": "mock-model",
                COORDINATOR_SCOPE: forged,
            }),
            binding_key: None,
            project_path: project_path.clone(),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_auth_mode_provider(mode_provider(AuthMode::Open));
        admit_channel_turn(
            &routes,
            7,
            "conv-plain",
            AdmitTurnRequest {
                command_id: format!("cmd-plain-{is_human}"),
                text: "hi".into(),
                reply_quotes: Vec::new(),
                origin: json!({ "channel": "telegram" }),
                is_human,
            },
        )
        .await
        .expect("admit_channel_turn");
        let cmds = store.commands.lock().unwrap();
        let cfg = cmds[0].1["config"].as_object().expect("config");
        assert!(
            !cfg.contains_key(COORDINATOR_SCOPE),
            "unbound channel turn must strip forged {COORDINATOR_SCOPE} (is_human={is_human})"
        );
    }

    // 2. Bound coordinator: forged scope is replaced with authoritative scope on attended
    //    human turns, and never stamped on non-human `virtual_user` turns.
    for is_human in [true, false] {
        let store = Arc::new(ScopedChannelStore {
            bound_sqlite_owner: None,
            bound_tenant: Some(1),
            settings: json!({
                "model": "mock-model",
                "projectPath": project_path,
                COORDINATOR_SCOPE: forged,
            }),
            binding_key: Some(binding_key.clone()),
            project_path: project_path.clone(),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_auth_mode_provider(mode_provider(AuthMode::Open));
        admit_channel_turn(
            &routes,
            7,
            "conv-coord",
            AdmitTurnRequest {
                command_id: format!("cmd-coord-{is_human}"),
                text: "status".into(),
                reply_quotes: Vec::new(),
                origin: json!({ "channel": "telegram" }),
                is_human,
            },
        )
        .await
        .expect("admit_channel_turn");
        let cmds = store.commands.lock().unwrap();
        let cfg = cmds[0].1["config"].as_object().expect("config");
        if is_human {
            assert_eq!(cfg.get(COORDINATOR_SCOPE), Some(&expected_scope));
        } else {
            assert!(
                !cfg.contains_key(COORDINATOR_SCOPE),
                "non-human bound coordinator channel turn must not carry {COORDINATOR_SCOPE}"
            );
        }
    }

    // 3. Personal-mode tenant consistency vs multi-user & SQLite.
    for (mode, sqlite_owner, bound_tenant, is_human, want_scope_tenant, want_principal_tenant) in [
        (AuthMode::Open, None, Some(1_u64), true, None, Some("1")),
        (AuthMode::Open, None, Some(1_u64), false, None, None),
        (AuthMode::Private, None, Some(1_u64), true, None, Some("1")),
        (
            AuthMode::MultiUser,
            None,
            Some(1_u64),
            true,
            Some("1"),
            Some("1"),
        ),
        (
            AuthMode::MultiUser,
            None,
            Some(1_u64),
            false,
            Some("1"),
            None,
        ),
        (AuthMode::Open, Some(7_u64), None, true, None, Some("")),
        (
            AuthMode::MultiUser,
            Some(7_u64),
            Some(99_u64),
            true,
            None,
            Some(""),
        ),
    ] {
        let store = Arc::new(ScopedChannelStore {
            bound_sqlite_owner: sqlite_owner,
            bound_tenant,
            settings: json!({ "model": "mock-model" }),
            binding_key: None,
            project_path: project_path.clone(),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_auth_mode_provider(mode_provider(mode));
        admit_channel_turn(
            &routes,
            7,
            "conv-tenant",
            AdmitTurnRequest {
                command_id: format!("cmd-{}-{is_human}", mode.as_str()),
                text: "hello".into(),
                reply_quotes: Vec::new(),
                origin: json!({ "channel": "telegram" }),
                is_human,
            },
        )
        .await
        .expect("admit_channel_turn");
        let cmds = store.commands.lock().unwrap();
        let cfg = cmds[0].1["config"].as_object().expect("config");
        assert_eq!(
            cfg.get(ATTEMPT_SCOPE),
            Some(&capture_attempt_scope(7, want_scope_tenant, "conv-tenant")),
            "mode={mode:?} sqlite_owner={sqlite_owner:?} bound_tenant={bound_tenant:?} is_human={is_human}"
        );
        assert_eq!(
            cfg.get("_turnPrincipalTenantId").and_then(Value::as_str),
            want_principal_tenant,
            "mode={mode:?} sqlite_owner={sqlite_owner:?} bound_tenant={bound_tenant:?} is_human={is_human}"
        );
    }
}

#[tokio::test]
async fn admit_channel_turn_human_reply_auto_closes_proactive_question_while_nonhuman_does_not() {
    struct ChannelQuestionStore {
        records: std::sync::Mutex<HashMap<(String, String), (Value, i64)>>,
    }
    impl ApiStoragePort for ChannelQuestionStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => Ok(json!({
                    "metadata": { "rev": 1, "settings": { "model": "mock-model" } }
                })),
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .records
                        .lock()
                        .unwrap()
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(v, ver)| json!({ "key": key, "value": v, "version": ver }))
                        .unwrap_or(Value::Null))
                }
                _ => Ok(Value::Null),
            }
        }
        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "turn.create_pair" => Ok(json!({
                    "turn": { "turnId": "turn-chan-42" },
                    "attempt": { "attemptId": "att-chan-42" }
                })),
                "record.put" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let mut guard = self.records.lock().unwrap();
                    let next_ver = guard
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(_, v)| v + 1)
                        .unwrap_or(1);
                    guard.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                    Ok(json!({ "version": next_ver }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    let store = Arc::new(ChannelQuestionStore {
        records: std::sync::Mutex::new(HashMap::from([(
            (
                crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                "7:coord-ch:hg_ch_1".to_owned(),
            ),
            (
                json!({
                    "owner": 7,
                    "coordinatorId": "coord-ch",
                    "guidanceId": "hg_ch_1",
                    "blocking": false,
                    "status": "open",
                    "question": "Proceed from Feishu?"
                }),
                1i64,
            ),
        )])),
    });
    let data_dir = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

    // Non-human channel turn carrying guidanceId MUST NOT auto-close owner question.
    admit_channel_turn(
        &routes,
        7,
        "coord-ch",
        AdmitTurnRequest {
            command_id: "cmd-nonhuman".into(),
            text: "automated observation".into(),
            reply_quotes: Vec::new(),
            origin: json!({ "guidanceId": "hg_ch_1" }),
            is_human: false,
        },
    )
    .await
    .expect("nonhuman admit ok");
    assert_eq!(
        store
            .records
            .lock()
            .unwrap()
            .get(&(
                crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                "7:coord-ch:hg_ch_1".to_owned()
            ))
            .unwrap()
            .0["status"],
        json!("open")
    );

    // Authenticated human owner reply closes the matching question atomically.
    admit_channel_turn(
        &routes,
        7,
        "coord-ch",
        AdmitTurnRequest {
            command_id: "cmd-human-ans".into(),
            text: "Go ahead".into(),
            reply_quotes: Vec::new(),
            origin: json!({ "initiator": "human", "answersQuestionId": "hg_ch_1" }),
            is_human: true,
        },
    )
    .await
    .expect("human admit ok");
    let closed = store
        .records
        .lock()
        .unwrap()
        .get(&(
            crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
            "7:coord-ch:hg_ch_1".to_owned(),
        ))
        .unwrap()
        .0
        .clone();
    assert_eq!(closed["status"], json!("answered"));
    assert!(closed["answeredAt"].as_i64().unwrap_or(0) > 0);
    assert_eq!(closed["answeredByTurnId"], json!("turn-chan-42"));
}
