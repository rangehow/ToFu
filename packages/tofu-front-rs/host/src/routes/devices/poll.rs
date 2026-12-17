//! Authenticated desktop poll transport for the Home command engine.

use super::dispatch::CommandBinding;
use super::{
    ceiling_tiers, fabric::observe_manifest, read_device_policy, read_node_row, require_owner_id,
    tenant_id_str, AuthContext, NativeRoutes, RouteStorageError, BRIDGE_SCOPE,
};
use crate::auth::PROCESS_AGENT_KEY_ID;
use crate::desktop_domain::state::AgentRegistration;
use serde_json::{json, Map, Value};

pub(in crate::routes) struct DevicePollReply {
    pub(in crate::routes) manifest_resync_required: bool,
    pub(in crate::routes) commands: Value,
    pub(in crate::routes) pending_fingerprint: Option<String>,
}

impl DevicePollReply {
    fn ready(manifest_resync_required: bool, commands: Value) -> Self {
        Self {
            manifest_resync_required,
            commands,
            pending_fingerprint: None,
        }
    }
}

async fn pending_fingerprint(
    routes: &NativeRoutes,
    principal: &AuthContext,
    frame: &Map<String, Value>,
) -> Result<Option<String>, RouteStorageError> {
    if !principal.scopes.contains(BRIDGE_SCOPE) || principal.is_process_agent() {
        return Ok(None);
    }
    let (Some(owner), Some(node_id)) = (
        require_owner_id(Some(principal)),
        frame.get("agent_id").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let Some((node, _)) = read_node_row(routes, owner, node_id).await? else {
        return Ok(None);
    };
    if node.get("nodeId").and_then(Value::as_str) != Some(node_id) {
        return Ok(None);
    }
    Ok(
        crate::desktop_domain::pending_poll_fingerprint(&node, &principal.key_id)
            .map(ToOwned::to_owned),
    )
}

pub(in crate::routes) async fn poll_device(
    routes: &NativeRoutes,
    principal: &AuthContext,
    frame: &Map<String, Value>,
    batches: Option<(&[Value], &[Value])>,
    now: f64,
) -> Result<DevicePollReply, RouteStorageError> {
    // The packaged app's in-process node has no registry record and never
    // contributes a fabric manifest; it is the owner's own loopback device.
    let process_agent = principal.key_id == PROCESS_AGENT_KEY_ID;
    let observed = if process_agent {
        Some(false)
    } else {
        observe_manifest(routes, principal, frame, batches.is_some()).await?
    };
    if observed.is_none() && batches.is_some() {
        if let Some(fingerprint) = pending_fingerprint(routes, principal, frame).await? {
            return Ok(DevicePollReply {
                manifest_resync_required: false,
                commands: json!([]),
                pending_fingerprint: Some(fingerprint),
            });
        }
    }
    let (Some(resync), Some((results, streams))) = (observed, batches) else {
        return Ok(DevicePollReply::ready(observed.unwrap_or(false), json!([])));
    };
    let (Some(owner), Some(node_id)) = (
        require_owner_id(Some(principal)),
        frame.get("agent_id").and_then(Value::as_str),
    ) else {
        return Ok(DevicePollReply::ready(resync, json!([])));
    };
    let (policy, _) = read_device_policy(routes, owner).await?;
    if !process_agent {
        // Re-read the binding after awaiting manifest and policy I/O.
        let Some((node, _)) = read_node_row(routes, owner, node_id).await? else {
            return Ok(DevicePollReply::ready(resync, json!([])));
        };
        if node["state"] != "active" || node["credentialId"].as_str() != Some(&principal.key_id) {
            return Ok(DevicePollReply::ready(resync, json!([])));
        }
    }
    let tenant = tenant_id_str(Some(principal));
    let binding = CommandBinding::new(owner, &tenant, node_id, &principal.key_id);
    let engine = &routes.desktop_commands.engine;
    let engine_unavailable = |_| {
        RouteStorageError::new(
            "desktop_engine_unavailable",
            "Desktop command queue is unavailable",
            true,
            None,
            None,
        )
    };
    let connection = engine
        .register_agent(AgentRegistration {
            agent_id: &binding.agent_key,
            meta: frame,
            user_id: &binding.owner_scope,
            key_id: &principal.key_id,
            now,
            merged_manifest: Value::Null,
            resync_required: resync,
        })
        .map_err(engine_unavailable)?;
    if !streams.is_empty() {
        engine
            .resolve_streams(streams, &binding.agent_key, &binding.owner_scope, now)
            .map_err(engine_unavailable)?;
    }
    if !results.is_empty() {
        let settled = engine.resolve_results(results, &binding.agent_key, &binding.owner_scope);
        if settled["count"].as_u64().is_some_and(|count| count > 0) {
            routes.desktop_commands.completed.notify_waiters();
        }
    }
    let mut commands = engine
        .take_pending_commands(
            &binding.agent_key,
            &binding.owner_scope,
            ceiling_tiers(&policy, node_id),
            now,
        )
        .map_err(engine_unavailable)?;
    if let Some(commands) = commands.as_array_mut() {
        for command in commands {
            command["target_agent_id"] = Value::from(node_id);
        }
    }
    if routes.task_execution().is_some() && !process_agent {
        let connection = if connection.is_null() {
            engine.agent_snapshot(&binding.agent_key)
        } else {
            connection
        };
        let observation = super::wake::Observation {
            owner,
            tenant: &tenant,
            node_id,
            credential_id: &principal.key_id,
            connection: &connection,
            observed_at: now,
        };
        if let Err(error) = super::wake::deliver_observation(routes, observation).await {
            eprintln!("Desktop wake scan failed: {}", error.code);
        }
    }
    Ok(DevicePollReply::ready(resync, commands))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_domain::state::NewCommand;
    use crate::routes::{now_seconds, ApiStoragePort};
    use bytes::Bytes;
    use http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode};
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct PollStore {
        key: Mutex<&'static str>,
        gui: std::sync::atomic::AtomicBool,
    }

    impl ApiStoragePort for PollStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let picked_credential = *self.key.lock().unwrap();
            if operation == "credential.list" {
                assert_eq!(payload["owner_user_id"], 1);
                return Ok(json!([{"id": picked_credential, "scopes": ["agents:bridge"]}]));
            }
            assert_eq!(payload["user_id"], 1);
            if operation == "conversation.get" {
                assert_eq!(payload["derive_messages"], false);
                return Ok(json!({"metadata":{"settings":{
                    "desktopEnabled":payload["conv_id"]!="off",
                    "desktopControlEnabled":payload["conv_id"]!="legacy"
                }}}));
            }
            let node = json!({"version":1,"owner":1,"nodeId":"gpu-01","state":"active",
                "credentialId": picked_credential,"name":"GPU","kind":"computer"});
            if operation == "record.list" {
                assert_eq!(payload["namespace"], super::super::NODE_REGISTRY_NAMESPACE);
                return Ok(json!([{"key":"1:gpu-01","version":1,"value":node}]));
            }
            assert_eq!(operation, "record.get");
            match payload["namespace"].as_str().unwrap() {
                super::super::NODE_REGISTRY_NAMESPACE => Ok(json!({
                    "version": 1, "value": node
                })),
                super::super::DEVICE_POLICY_NAMESPACE => {
                    let mut policy = super::super::empty_policy_record(1);
                    policy.get_mut("ceilings").unwrap()["gpu-01"] = json!({
                        "write": false, "exec": true, "gui": self.gui.load(std::sync::atomic::Ordering::Relaxed), "egress": false, "codex_login": false
                    });
                    Ok(json!({"version":1,"value":policy}))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            panic!("a poll without inventory does not persist a manifest")
        }
    }

    fn principal(key: &str, tenant: &str) -> AuthContext {
        AuthContext {
            key_id: key.to_owned(),
            name: "test bridge".to_owned(),
            scopes: ["agents:bridge".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: Some(tenant.to_owned()),
        }
    }

    async fn poll(routes: &NativeRoutes, key: &str, tenant: &str, batches: Value) -> Value {
        let principal = principal(key, tenant);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        let mut envelope = json!({
            "agent": {"agent_id":"gpu-01", "protocol_version":3, "execution_slots":0,
                "protocol_features":{"resource_manifest":1,"desktop_step":1},
                "capabilities":{"exec":true,"codex_login":true,"gui":batches["gui"]==true},
                "active_command_ids":batches["active"].as_array().cloned().unwrap_or_default()},
            "results": batches["results"].as_array().cloned().unwrap_or_default(),
            "streams": batches["streams"].as_array().cloned().unwrap_or_default(),
        });
        if batches["without_manifest_feature"] == true {
            envelope["agent"]
                .as_object_mut()
                .unwrap()
                .remove("protocol_features");
        }
        let response = routes
            .handle(
                &Method::POST,
                "/api/desktop/poll",
                None,
                &headers,
                Bytes::from(serde_json::to_vec(&envelope).unwrap()),
                Some(&principal),
                "poll-test",
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn offline_pairing_keeps_its_last_route_and_refreshes_it_on_reconnect() {
        let routes = NativeRoutes::with_store(Arc::new(PollStore {
            key: Mutex::new("key-1"),
            gui: false.into(),
        }));
        let principal = principal("key-1", "tenant-1");
        let register = |route, at| {
            let frame = json!({
                "agent_id": "gpu-01", "protocol_version": 3, "execution_slots": 0,
                "active_command_ids": [], "route": route,
            });
            let routes = &routes;
            let principal = &principal;
            async move {
                poll_device(
                    routes,
                    principal,
                    frame.as_object().unwrap(),
                    Some((&[], &[])),
                    at,
                )
                .await
                .unwrap();
            }
        };
        let presence =
            || super::super::desktop_release::read_desktop_presence(&routes, 1, "tenant-1");
        let now = now_seconds();
        register(
            "browser_relay",
            now - crate::desktop_domain::config::connected_window_s() - 1.0,
        )
        .await;
        let offline = presence().await.unwrap();
        assert_eq!(offline.nodes[0]["online"], false);
        assert_eq!(offline.nodes[0]["route"], "browser_relay");
        register("direct", now).await;
        let online = presence().await.unwrap();
        assert_eq!(online.nodes[0]["online"], true);
        assert_eq!(online.nodes[0]["route"], "direct");
    }

    #[tokio::test]
    async fn process_agent_polls_without_a_registry_record() {
        struct NoRegistry;
        impl ApiStoragePort for NoRegistry {
            fn query(
                &self,
                operation: &str,
                _: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(operation, "record.get");
                Ok(Value::Null)
            }

            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                panic!("the in-process node never persists a manifest")
            }
        }

        let routes = NativeRoutes::with_store(Arc::new(NoRegistry));
        let binding = CommandBinding::new(1, "tenant-1", "gpu-01", PROCESS_AGENT_KEY_ID);
        routes
            .desktop_commands
            .engine
            .enqueue_command(NewCommand {
                cmd_type: "desktop_list_files".to_owned(),
                params: json!({"path":"."}),
                target_agent_id: Some(binding.agent_key.clone()),
                user_id: binding.owner_scope.clone(),
                cmd_id: "process-cmd".to_owned(),
                ttl: None,
                stream_limits: None,
                fire_and_forget: false,
                now: now_seconds(),
            })
            .unwrap();

        let mut process = principal(PROCESS_AGENT_KEY_ID, "tenant-1");
        process.key_id = PROCESS_AGENT_KEY_ID.to_owned();
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        let envelope = json!({
            "agent": {"agent_id":"gpu-01", "protocol_version":3, "execution_slots":0,
                "active_command_ids":[]},
            "results": [], "streams": [],
        });
        let response = routes
            .handle(
                &Method::POST,
                "/api/desktop/poll",
                None,
                &headers,
                Bytes::from(serde_json::to_vec(&envelope).unwrap()),
                Some(&process),
                "process-poll-test",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["commands"][0]["id"], "process-cmd");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn desktop_step_checks_consent_and_both_gui_gates_before_the_bound_poll() {
        use std::{io, net::Shutdown, sync::atomic::Ordering, time::Duration};
        use tofu_resource_fabric::network::relay_socket::{connect, request_desktop_step};

        let store = Arc::new(PollStore {
            key: Mutex::new("bridge-1"),
            gui: false.into(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let engine = &routes.desktop_commands.engine;
        let dir = tempfile::tempdir().unwrap();
        let _server =
            crate::resource_egress::Listener::bind(dir.path(), 1, routes.clone(), |pid| {
                pid == std::process::id()
            })
            .unwrap();
        let ttl = Duration::from_secs_f64(crate::desktop_domain::config::command_ttl_s());
        let start = |conv: &'static str, node: &'static str, action: Value| {
            let mut client = connect(dir.path(), ttl).unwrap();
            let cancel = client.try_clone().unwrap();
            let call = tokio::task::spawn_blocking(move || {
                request_desktop_step(&mut client, 1, conv, "attempt:call", node, &action)
            });
            (call, cancel)
        };
        let enabled = json!({"gui":true});
        let observe = json!({"action":"observe"});
        let denied = |conv, node, action| {
            let (call, _) = start(conv, node, action);
            async move {
                assert_eq!(
                    call.await.unwrap().unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
                assert_eq!(engine.pending_commands_count(), 0);
            }
        };
        poll(&routes, "bridge-1", "", enabled.clone()).await;
        denied("chat", "gpu-01", observe.clone()).await; // Home ceiling
        store.gui.store(true, Ordering::Relaxed);
        poll(&routes, "bridge-1", "", json!({})).await;
        denied("chat", "gpu-01", observe.clone()).await; // device switch
        poll(&routes, "bridge-1", "", enabled.clone()).await;
        denied("off", "gpu-01", observe.clone()).await;
        denied("legacy", "gpu-01", observe.clone()).await;
        denied("worker-1", "gpu-01", observe.clone()).await;
        denied("chat", "other", observe.clone()).await;
        denied("chat", "gpu-01", json!({"action":"click","x":1,"y":2})).await;
        *store.key.lock().unwrap() = "bridge-2";
        denied("chat", "gpu-01", observe.clone()).await;
        *store.key.lock().unwrap() = "bridge-1";

        let await_pending = |count| async move {
            tokio::time::timeout(ttl, async {
                while engine.pending_commands_count() != count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        };
        let (call, cancel) = start("chat", "gpu-01", observe.clone());
        await_pending(1).await;
        cancel.shutdown(Shutdown::Both).unwrap();
        assert!(call.await.unwrap().is_err());
        await_pending(0).await;
        assert_eq!(
            poll(&routes, "bridge-1", "", enabled.clone()).await["commands"],
            json!([])
        );

        let (call, _) = start("chat", "gpu-01", observe.clone());
        await_pending(1).await;
        routes
            .desktop_commands
            .revoke_desktop_steps(1, "another-chat");
        assert_eq!(engine.pending_commands_count(), 1);
        routes.desktop_commands.revoke_desktop_steps(1, "chat");
        assert_eq!(
            call.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(
            poll(&routes, "bridge-1", "", enabled.clone()).await["commands"],
            json!([])
        );

        let (call, _) = start("chat", "gpu-01", observe.clone());
        await_pending(1).await;
        assert_eq!(
            poll(&routes, "bridge-1", "other", enabled.clone()).await["commands"],
            json!([])
        );
        let pickup = poll(&routes, "bridge-1", "", enabled).await;
        let command = &pickup["commands"][0];
        assert_eq!(command["type"], "desktop_step");
        assert_eq!(command["home_tiers"]["gui"], true);
        assert_eq!(command["target_agent_id"], "gpu-01");
        assert_eq!(command["params"], observe);
        let result = json!({"frame_id":"a".repeat(64),"applied":false,"stale":false});
        poll(
            &routes,
            "bridge-1",
            "",
            json!({"gui":true,"results":[{"id":command["id"],"result":result}]}),
        )
        .await;
        assert_eq!(call.await.unwrap().unwrap(), result);
        assert_eq!(engine.pending_commands_count(), 0);
    }

    #[tokio::test]
    async fn http_poll_replays_and_settles_only_the_bound_desktop() {
        let store = Arc::new(PollStore {
            key: Mutex::new("bridge-1"),
            gui: false.into(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let binding = CommandBinding::new(1, "tenant-1", "gpu-01", "bridge-1");
        let engine = &routes.desktop_commands.engine;
        for (id, cmd_type) in [
            ("cmd-1", "project_run_command"),
            ("cmd-2", "codex_login_read"),
        ] {
            engine
                .enqueue_command(NewCommand {
                    cmd_type: cmd_type.to_owned(),
                    params: json!({}),
                    target_agent_id: Some(binding.agent_key.clone()),
                    user_id: binding.owner_scope.clone(),
                    cmd_id: id.to_owned(),
                    ttl: None,
                    stream_limits: None,
                    fire_and_forget: false,
                    now: now_seconds(),
                })
                .unwrap();
        }

        assert_eq!(
            poll(&routes, "wrong-key", "tenant-1", json!({})).await["commands"],
            json!([])
        );
        assert_eq!(
            poll(&routes, "bridge-1", "tenant-2", json!({})).await["commands"],
            json!([])
        );
        let first = poll(
            &routes,
            "bridge-1",
            "tenant-1",
            json!({"without_manifest_feature":true}),
        )
        .await;
        assert_eq!(first["manifest_resync_required"], false);
        assert_eq!(first["commands"].as_array().unwrap().len(), 1);
        let command = &first["commands"][0];
        assert_eq!(command["id"], "cmd-1");
        assert_eq!(command["type"], "project_run_command");
        assert_eq!(command["target_agent_id"], "gpu-01");
        assert_eq!(command["home_tiers"]["exec"], true);
        assert_eq!(command["home_tiers"]["codex_login"], false);
        assert!(engine.command_snapshot("cmd-2", false)["error"]
            .as_str()
            .unwrap()
            .contains("permission_denied"));
        assert_eq!(
            poll(&routes, "bridge-1", "tenant-1", json!({})).await["commands"],
            first["commands"]
        );
        assert_eq!(
            poll(&routes, "bridge-1", "tenant-1", json!({"active":["cmd-1"]})).await["commands"],
            json!([])
        );

        let completed = json!({
            "results":[{"id":"cmd-1","result":{"exit_code":0},"error":null}],
            "streams":[{"cmd_id":"cmd-1","seq":1,"stream":"stdout","data":"complete","done":false},
                {"cmd_id":"cmd-1","seq":2,"stream":"meta","data":"","done":true}],
        });
        *store.key.lock().unwrap() = "bridge-2";
        for (key, tenant) in [("bridge-1", "tenant-1"), ("bridge-2", "tenant-1")] {
            assert_eq!(
                poll(&routes, key, tenant, completed.clone()).await["commands"],
                json!([])
            );
            assert_ne!(engine.command_snapshot("cmd-1", false)["settled"], true);
            assert!(engine.stream_snapshot("cmd-1").is_null());
        }
        *store.key.lock().unwrap() = "bridge-1";
        assert_eq!(
            poll(&routes, "bridge-1", "tenant-1", completed.clone()).await["commands"],
            json!([])
        );
        assert_eq!(
            engine.command_snapshot("cmd-1", false)["result"],
            json!({"exit_code":0})
        );
        let streams = engine.stream_frames("cmd-1", 0, now_seconds()).unwrap();
        assert_eq!(streams[0].as_array().unwrap().len(), 2);
        assert_eq!(streams[1], true);
        poll(&routes, "bridge-1", "tenant-1", completed).await;
        assert_eq!(
            engine.stream_frames("cmd-1", 0, now_seconds()).unwrap(),
            streams
        );
        engine.retire_command("cmd-1");
        let mut owner = principal("user-key", "tenant-1");
        owner.scopes = ["admin".to_owned()].into_iter().collect();
        let headers = HeaderMap::new();
        let inspect = |method, who| {
            routes.handle(
                method,
                "/api/v4/desktop/streams/cmd-1",
                None,
                &headers,
                Bytes::new(),
                Some(who),
                "stream-inspect-test",
            )
        };
        let response = inspect(&Method::GET, &owner).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[http::header::CACHE_CONTROL],
            "private, no-store"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["data"]["stdout"], "complete");
        assert_eq!(reply["data"]["stderr"], "");
        assert_eq!(reply["data"]["done"], true);
        assert_eq!(reply["data"]["last_seq"], 2);
        let response = inspect(&Method::HEAD, &owner).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());
        let mut other = owner.clone();
        other.tenant_id = Some("tenant-2".to_owned());
        assert_eq!(
            inspect(&Method::GET, &other).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let mut other = owner.clone();
        other.owner_user_id = Some(2);
        assert_eq!(
            inspect(&Method::GET, &other).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
}
