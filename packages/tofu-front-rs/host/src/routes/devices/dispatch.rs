//! Owner-bound use of the Home command queue by native HTTP callers.

use super::{
    ceiling_tiers, now_seconds, random_hex, read_device_policy_from_store,
    read_node_row_from_store, sha256_hex,
};
use crate::routes::RouteStore;
use serde_json::{json, Value};
use std::time::Duration;
use tofu_desktop::{state::NewCommand, DesktopEngine};
use tokio::sync::Notify;
use tokio::time::{timeout_at, Instant};

// Shared desktop login uses a five-second pickup and result deadline.
const CODEX_LOGIN_DEADLINE: Duration = Duration::from_secs(5);
// Preserve the subscription-adapter status command's reply deadline.
const ADAPTER_STATUS_DEADLINE: Duration = Duration::from_secs(12);
// The existing adapter stop protocol allows receipt of the process exit for 15 seconds.
const ADAPTER_STOP_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Clone, Eq, PartialEq)]
pub(super) struct CommandBinding {
    pub(super) owner_scope: String,
    pub(super) agent_key: String,
}

impl CommandBinding {
    pub(super) fn owner_scope(owner: i64, tenant: &str) -> String {
        json!([owner, tenant]).to_string()
    }

    pub(super) fn new(owner: i64, tenant: &str, node_id: &str, credential_id: &str) -> Self {
        let key = json!([owner, tenant, node_id, credential_id]).to_string();
        Self {
            owner_scope: Self::owner_scope(owner, tenant),
            agent_key: sha256_hex(key.as_bytes()),
        }
    }
}

#[derive(Default)]
pub(in crate::routes) struct DesktopCommands {
    pub(super) engine: DesktopEngine,
    pub(super) completed: Notify,
}

struct PendingCommand<'a> {
    engine: &'a DesktopEngine,
    id: String,
}

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        self.engine.retire_command(&self.id);
    }
}

impl DesktopCommands {
    pub(in crate::routes) async fn read_adapter_status(
        &self,
        owner: i64,
        tenant: &str,
        node: &str,
        credential: &str,
    ) -> Option<Value> {
        self.request_adapter(owner, tenant, node, credential, "adapter_status", ADAPTER_STATUS_DEADLINE)
            .await
    }

    pub(in crate::routes) async fn stop_adapter(
        &self,
        owner: i64,
        tenant: &str,
        node: &str,
        credential: &str,
    ) -> Option<Value> {
        self.request_adapter(owner, tenant, node, credential, "adapter_stop", ADAPTER_STOP_DEADLINE)
            .await
    }

    async fn request_adapter(
        &self,
        owner: i64,
        tenant: &str,
        node: &str,
        credential: &str,
        command_type: &str,
        deadline: Duration,
    ) -> Option<Value> {
        let binding = CommandBinding::new(owner, tenant, node, credential);
        if self.engine.online_connection(&binding.agent_key, &binding.owner_scope, now_seconds()).is_null() {
            return None;
        }
        let nonce = random_hex(16).ok()?;
        self.run_command(
            NewCommand {
                cmd_type: command_type.to_owned(),
                params: json!({}),
                target_agent_id: Some(binding.agent_key),
                user_id: binding.owner_scope,
                cmd_id: format!("{command_type}:{nonce}"),
                ttl: Some(tofu_desktop::config::command_ttl_s()),
                stream_limits: None,
                fire_and_forget: false,
                now: now_seconds(),
            },
            deadline,
        )
        .await
    }

    pub(super) fn command_stream(
        &self,
        owner: i64,
        tenant: &str,
        command_id: &str,
    ) -> Result<Value, tofu_desktop::DesktopError> {
        self.engine.owned_command_stream(
            command_id,
            &CommandBinding::owner_scope(owner, tenant),
            now_seconds(),
        )
    }

    pub(in crate::routes) async fn codex_binding(
        &self,
        store: &RouteStore,
        owner: i64,
        tenant: &str,
        node_id: &str,
    ) -> Option<String> {
        let (policy, _) = read_device_policy_from_store(store, owner).await.ok()?;
        if ceiling_tiers(&policy, node_id)["codex_login"] != true {
            return None;
        }
        let (node, _) = read_node_row_from_store(store, owner, node_id)
            .await
            .ok()??;
        if node["state"] != "active" || node["nodeId"] != node_id {
            return None;
        }
        let credential = node["credentialId"].as_str()?;
        let binding = CommandBinding::new(owner, tenant, node_id, credential);
        let agent = self.engine.agent_snapshot(&binding.agent_key);
        let codex_login = &agent["capabilities"]["codex_login"];
        if self
            .engine
            .online_connection(&binding.agent_key, &binding.owner_scope, now_seconds())
            .is_null()
            || !(codex_login.as_u64() == Some(1) || codex_login.as_bool() == Some(true))
        {
            return None;
        }
        Some(credential.to_owned())
    }

    pub(in crate::routes) async fn read_codex_login(
        &self,
        owner: i64,
        tenant: &str,
        node_id: &str,
        credential: &str,
        account: &str,
    ) -> Option<Value> {
        let binding = CommandBinding::new(owner, tenant, node_id, credential);
        let nonce = random_hex(16).ok()?;
        let id = format!("codex-login:{nonce}");
        self.run_command(
            NewCommand {
                cmd_type: "codex_login_read".to_owned(),
                params: json!({"account_id":account}),
                target_agent_id: Some(binding.agent_key),
                user_id: binding.owner_scope,
                cmd_id: id,
                ttl: Some(CODEX_LOGIN_DEADLINE.as_secs_f64()),
                stream_limits: None,
                fire_and_forget: false,
                now: now_seconds(),
            },
            CODEX_LOGIN_DEADLINE,
        )
        .await
    }

    #[cfg(target_os = "linux")]
    pub(super) fn workspace_operation_available(
        &self,
        link: &super::super::desktop_workspace::Link,
        command: &str,
    ) -> bool {
        let binding = CommandBinding::new(link.owner, &link.tenant, &link.node, &link.credential);
        self.workspace_feature_available(&binding, command)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn workspace_command_services_available(
        &self, link: &super::super::desktop_workspace::Link,
        minimum_version: u64,
    ) -> bool {
        let binding = CommandBinding::new(link.owner, &link.tenant, &link.node, &link.credential);
        self.engine.agent_snapshot(&binding.agent_key)["protocol_features"]
            [tofu_resource_fabric::native_workspace::EXEC_SERVICES_FEATURE]
            .as_u64().is_some_and(|version| version >= minimum_version)
    }

    #[cfg(unix)]
    fn workspace_feature_available(&self, binding: &CommandBinding, command: &str) -> bool {
        use tofu_resource_fabric::network::public_page::{STREAM_COMMAND, STREAM_FEATURE};
        let feature = if command == STREAM_COMMAND {
            Some(STREAM_FEATURE)
        } else if command == tofu_resource_fabric::network::tcp_service::OPEN_COMMAND {
            Some(tofu_resource_fabric::network::tcp_service::FEATURE)
        } else {
            tofu_resource_fabric::native_workspace::feature_for_command(command)
        };
        feature.is_some_and(|feature| {
                self.engine.agent_snapshot(&binding.agent_key)["protocol_features"][feature]
                    .as_u64()
                    .is_some_and(|version| version >= 1)
            })
    }

    #[cfg(unix)]
    pub(in crate::routes) async fn workspace_command(
        &self,
        link: &super::super::desktop_workspace::Link,
        command: &'static str,
        id: String,
        params: Value,
    ) -> Option<Value> {
        let binding = CommandBinding::new(link.owner, &link.tenant, &link.node, &link.credential);
        if !self.workspace_feature_available(&binding, command) {
            return None;
        }
        let ttl = Duration::from_secs_f64(tofu_desktop::config::command_ttl_s());
        self.run_command(
            NewCommand {
                cmd_type: command.into(),
                params,
                target_agent_id: Some(binding.agent_key),
                user_id: binding.owner_scope,
                cmd_id: id,
                ttl: None,
                stream_limits: None,
                fire_and_forget: false,
                now: now_seconds(),
            },
            ttl,
        )
        .await
    }

    pub(super) fn public_web_stream_available(&self, binding: &CommandBinding) -> bool {
        #[cfg(unix)]
        return self.workspace_feature_available(binding, tofu_resource_fabric::network::public_page::STREAM_COMMAND);
        #[cfg(not(unix))]
        { let _ = binding; false }
    }

    pub(super) fn public_web_scope_available(
        &self,
        binding: &CommandBinding,
        scope: tofu_resource_fabric::network::public_page::PublicWebScope,
    ) -> bool {

        self.web_feature_available(binding, scope.feature())
    }

    pub(super) fn web_feature_available(&self, binding: &CommandBinding, feature: &str) -> bool {
        let agent = self.engine.agent_snapshot(&binding.agent_key);
        agent["protocol_features"][feature].as_u64().is_some_and(|version| version >= 1)
            && agent["capabilities"]["egress"] == true
            && !self
                .engine
                .online_connection(&binding.agent_key, &binding.owner_scope, now_seconds())
                .is_null()
    }

    pub(super) async fn read_public_page(
        &self,
        binding: CommandBinding,
        page: &tofu_resource_fabric::network::public_page::PublicPage,
        scope: tofu_resource_fabric::network::public_page::PublicWebScope,
        delegated: bool,
    ) -> Option<Result<
        tofu_resource_fabric::network::public_page::PublicPageReply,
        tofu_resource_fabric::network::public_page::WebRouteFailure,
    >> {
        if !self.public_web_scope_available(&binding, scope) {
            return None;
        }
        let feature = scope.feature();
        let ttl = tofu_desktop::config::command_ttl_s();
        let mut params = json!({"target": feature, "method": "GET", "url": page.target()});
        if delegated {
            params["delegated"] = true.into();
        }
        let result = self
            .run_command(
                NewCommand {
                    cmd_type: "egress_http".into(),
                    params,
                    target_agent_id: Some(binding.agent_key),
                    user_id: binding.owner_scope,
                    cmd_id: format!("{feature}:{}", random_hex(16).ok()?),
                    ttl: Some(ttl),
                    stream_limits: None,
                    fire_and_forget: false,
                    now: now_seconds(),
                },
                Duration::from_secs_f64(ttl),
            )
            .await?;
        if result.get("failure").is_some() {
            return serde_json::from_value(result).ok().map(Err);
        }
        serde_json::from_value(result).ok().map(Ok)
    }

    pub(super) async fn probe_delegated_public_web(
        &self,
        binding: CommandBinding,
        target: String,
    ) -> Option<u16> {
        use tofu_resource_fabric::network::public_page::{DELEGATION_FEATURE, PROBE_COMMAND};
        if !self.web_feature_available(&binding, DELEGATION_FEATURE) {
            return None;
        }
        let ttl = tofu_desktop::config::command_ttl_s();
        let result = self.run_command(
            NewCommand {
                cmd_type: PROBE_COMMAND.into(),
                params: json!({"target": target}),
                target_agent_id: Some(binding.agent_key),
                user_id: binding.owner_scope,
                cmd_id: format!("{PROBE_COMMAND}:{}", random_hex(16).ok()?),
                ttl: Some(ttl),
                stream_limits: None,
                fire_and_forget: false,
                now: now_seconds(),
            },
            Duration::from_secs_f64(ttl),
        ).await?;
        let status = u16::try_from(result["status"].as_u64()?).ok()?;
        (200..600).contains(&status).then_some(status)
    }

    async fn run_command(&self, command: NewCommand, ttl: Duration) -> Option<Value> {
        let completion_owned = matches!(command.cmd_type.as_str(),
            tofu_resource_fabric::native_workspace::EXECUTE
                | tofu_resource_fabric::native_workspace::UPLOAD_FILE
                | tofu_resource_fabric::network::public_page::STREAM_COMMAND
        );
        let deadline = Instant::now() + ttl;
        let id = command.cmd_id.clone();
        self.engine.enqueue_command(command).ok()?;
        let pending = PendingCommand {
            engine: &self.engine,
            id,
        };
        let mut inactive_since = None;
        loop {
            let notified = self.completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut command = self.engine.command_snapshot(&pending.id, false);
            if command.is_null() || (!completion_owned && Instant::now() >= deadline) {
                return None;
            }
            if command["settled"] == true {
                return command["error"].is_null().then(|| command["result"].take());
            }
            let now = Instant::now();
            let wait_until = if completion_owned && command["delivery_acknowledged"] == true {
                let window = Duration::from_secs_f64(tofu_desktop::config::connected_window_s());
                if self.engine.command_active_by_id(&pending.id, now_seconds()) {
                    inactive_since = None;
                    now + window
                } else {
                    // Active IDs and the terminal result can briefly differ
                    // while the front door applies one poll's outboxes.
                    *inactive_since.get_or_insert(now) + window
                }
            } else {
                deadline
            };
            if now >= wait_until {
                return None;
            }
            let _ = timeout_at(wait_until, notified).await;
        }
    }
}
