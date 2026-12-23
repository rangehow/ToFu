//! Owner-bound use of the Home command queue by native HTTP callers.

use super::{
    ceiling_tiers, now_seconds, random_hex, read_device_policy_from_store,
    read_node_row_from_store, sha256_hex,
};
use crate::desktop_domain::{
    state::{NewCommand, PendingPickup},
    DesktopEngine,
};
use crate::routes::RouteStore;
use serde_json::{json, Value};
use std::{fmt, io, time::Duration};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::routes) enum CommandFailure {
    Undelivered,
    Unavailable,
}

impl fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The paired workspace node could not complete the request.")
    }
}

impl std::error::Error for CommandFailure {}

struct PendingCommand<'a> {
    engine: &'a DesktopEngine,
    id: String,
}

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            self.engine.retire_command(&self.id);
        }
    }
}

#[cfg(target_os = "linux")]
impl crate::routes::NativeRoutes {
    /// A private Home request cannot select the tenant or forward arbitrary
    /// bridge commands. Resolve the current binding anew for every action.
    pub(crate) async fn desktop_step(
        &self,
        owner: i64,
        request: tofu_resource_fabric::network::relay_socket::DesktopStepRequest,
    ) -> tofu_resource_fabric::network::relay_socket::DesktopStepReply {
        use tofu_resource_fabric::network::relay_socket::DesktopStepReply::{
            Completed, Denied, Unknown,
        };

        if owner <= 0
            || request.call_id.is_empty()
            || request.conversation.is_empty()
            || tofu_contracts::desktop_step::validate(&request.params).is_err()
        {
            return Denied;
        }
        let node_id = &request.node_id;
        let conversation = &request.conversation;
        // The node journal keys replay protection by invocation, independent
        // of the action payload, connection epoch and any retry timing.
        // Reserve before awaiting storage so a concurrent revoke wins.
        let commands = &self.desktop_commands;
        let prefix = DesktopCommands::desktop_prefix(owner, conversation);
        let identity = json!([request.call_id, node_id]);
        let id = format!("{prefix}{}", sha256_hex(identity.to_string().as_bytes()));
        let Some(_check) = commands.engine.reserve_desktop_step(&id) else {
            return Unknown;
        };
        let payload = serde_json::Map::from_iter([
            ("user_id".into(), json!(owner)),
            ("conv_id".into(), json!(conversation)),
            ("derive_messages".into(), json!(false)),
        ]);
        let Ok((record, (policy, _), Some((node, _)))) = tokio::try_join!(
            self.query("conversation.get", payload),
            super::read_device_policy(self, owner),
            super::read_node_row(self, owner, node_id)
        ) else {
            return Denied;
        };
        if !record["metadata"]["settings"]
            .as_object()
            .is_some_and(|settings| {
                tofu_contracts::desktop_step::permitted(conversation, settings)
                    && settings.get("planMode").is_none_or(|value| value != true)
            })
            || ceiling_tiers(&policy, node_id)["gui"] != true
            || node["state"] != "active"
            || node["nodeId"].as_str() != Some(node_id)
            || node.get("kind").and_then(Value::as_str) != Some("computer")
        {
            return Denied;
        }
        let Some(credential) = node["credentialId"].as_str() else {
            return Denied;
        };
        // The execution socket authenticates personal Homes only.
        let binding = CommandBinding::new(owner, "", node_id, credential);
        let agent = commands.engine.agent_snapshot(&binding.agent_key);
        let now = now_seconds();
        let step_ver = agent["protocol_features"]["desktop_step"]
            .as_i64()
            .unwrap_or(0);
        let is_burst = request.params["action"] == "burst";
        let burst_ok = !is_burst
            || agent["protocol_features"]["desktop_burst"]
                .as_i64()
                .unwrap_or(0)
                >= 1;
        if agent["capabilities"]["gui"] != true
            || step_ver < 1
            || !burst_ok
            || commands
                .engine
                .online_connection(&binding.agent_key, &binding.owner_scope, now)
                .is_null()
        {
            return Denied;
        }

        let ttl = crate::desktop_domain::config::command_ttl_s();
        let command = NewCommand {
            cmd_type: "desktop_step".into(),
            params: request.params,
            target_agent_id: Some(binding.agent_key),
            user_id: binding.owner_scope,
            cmd_id: id,
            ttl: Some(ttl),
            stream_limits: None,
            fire_and_forget: false,
            now,
        };
        match commands
            .dispatch_command(command, Duration::from_secs_f64(ttl))
            .await
        {
            Ok(result) if result.is_object() && result.get("error").is_none() => Completed(result),
            _ => Unknown,
        }
    }
}

impl DesktopCommands {
    fn desktop_prefix(owner: i64, conversation: &str) -> String {
        let scope = json!([owner, conversation]);
        format!("desktop-step:{}:", sha256_hex(scope.to_string().as_bytes()))
    }

    pub(in crate::routes) fn revoke_desktop_steps(&self, owner: i64, conversation: &str) {
        if self.engine.withdraw_desktop_steps(
            &CommandBinding::owner_scope(owner, ""),
            &Self::desktop_prefix(owner, conversation),
        ) {
            self.completed.notify_waiters();
        }
    }

    pub(in crate::routes) async fn read_adapter_status(
        &self,
        owner: i64,
        tenant: &str,
        node: &str,
        credential: &str,
    ) -> Option<Value> {
        self.request_adapter(
            owner,
            tenant,
            node,
            credential,
            "adapter_status",
            ADAPTER_STATUS_DEADLINE,
        )
        .await
    }

    pub(in crate::routes) async fn stop_adapter(
        &self,
        owner: i64,
        tenant: &str,
        node: &str,
        credential: &str,
    ) -> Option<Value> {
        self.request_adapter(
            owner,
            tenant,
            node,
            credential,
            "adapter_stop",
            ADAPTER_STOP_DEADLINE,
        )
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
        if self
            .engine
            .online_connection(&binding.agent_key, &binding.owner_scope, now_seconds())
            .is_null()
        {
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
                ttl: Some(crate::desktop_domain::config::command_ttl_s()),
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
    ) -> Result<Value, crate::desktop_domain::DesktopError> {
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
        &self,
        link: &super::super::desktop_workspace::Link,
        minimum_version: u64,
    ) -> bool {
        let binding = CommandBinding::new(link.owner, &link.tenant, &link.node, &link.credential);
        self.engine.agent_snapshot(&binding.agent_key)["protocol_features"]
            [tofu_resource_fabric::native_workspace::EXEC_SERVICES_FEATURE]
            .as_u64()
            .is_some_and(|version| version >= minimum_version)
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
    ) -> Result<Value, CommandFailure> {
        let binding = CommandBinding::new(link.owner, &link.tenant, &link.node, &link.credential);
        if !self.workspace_feature_available(&binding, command) {
            return Err(CommandFailure::Undelivered);
        }
        let ttl = Duration::from_secs_f64(crate::desktop_domain::config::command_ttl_s());
        self.dispatch_command(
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
        return self.workspace_feature_available(
            binding,
            tofu_resource_fabric::network::public_page::STREAM_COMMAND,
        );
        #[cfg(not(unix))]
        {
            let _ = binding;
            false
        }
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
        agent["protocol_features"][feature]
            .as_u64()
            .is_some_and(|version| version >= 1)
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
    ) -> io::Result<Option<tofu_resource_fabric::network::public_page::PublicPageReply>> {
        use tofu_resource_fabric::network::public_page::WebRouteFailure;
        if !self.public_web_scope_available(&binding, scope) {
            return Ok(None);
        }
        let feature = scope.feature();
        let ttl = crate::desktop_domain::config::command_ttl_s();
        let mut params = json!({"target": feature, "method": "GET", "url": page.target()});
        if delegated {
            params["delegated"] = true.into();
        }
        let nonce = random_hex(16)
            .map_err(|_| io::Error::other("Could not identify the paired webpage request."))?;
        let result = self
            .dispatch_command(
                NewCommand {
                    cmd_type: "egress_http".into(),
                    params,
                    target_agent_id: Some(binding.agent_key),
                    user_id: binding.owner_scope,
                    cmd_id: format!("{feature}:{nonce}"),
                    ttl: Some(ttl),
                    stream_limits: None,
                    fire_and_forget: false,
                    now: now_seconds(),
                },
                Duration::from_secs_f64(ttl),
            )
            .await;
        let reply = match result {
            Ok(reply) => reply,
            Err(CommandFailure::Undelivered) => return Ok(None),
            Err(error) => return Err(io::Error::other(error)),
        };
        if reply.get("failure").is_some() {
            return match serde_json::from_value::<WebRouteFailure>(reply)
                .map_err(io::Error::other)?
            {
                WebRouteFailure::ConnectionUnavailable => Ok(None),
            };
        }
        serde_json::from_value(reply)
            .map(Some)
            .map_err(io::Error::other)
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
        let ttl = crate::desktop_domain::config::command_ttl_s();
        let result = self
            .run_command(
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
            )
            .await?;
        let status = u16::try_from(result["status"].as_u64()?).ok()?;
        (200..600).contains(&status).then_some(status)
    }

    async fn run_command(&self, command: NewCommand, ttl: Duration) -> Option<Value> {
        self.dispatch_command(command, ttl).await.ok()
    }

    async fn dispatch_command(
        &self,
        command: NewCommand,
        ttl: Duration,
    ) -> Result<Value, CommandFailure> {
        let web_read = matches!(
            command.cmd_type.as_str(),
            "egress_http" | tofu_resource_fabric::network::public_page::STREAM_COMMAND
        );
        let completion_owned = matches!(
            command.cmd_type.as_str(),
            tofu_resource_fabric::native_workspace::EXECUTE
                | tofu_resource_fabric::native_workspace::UPLOAD_FILE
                | tofu_resource_fabric::network::public_page::STREAM_COMMAND
        );
        let deadline = Instant::now() + ttl;
        let id = command.cmd_id.clone();
        self.engine
            .enqueue_command(command)
            .map_err(|_| CommandFailure::Unavailable)?;
        let mut pending = PendingCommand {
            engine: &self.engine,
            id,
        };
        let mut inactive_since = None;
        loop {
            let notified = self.completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut command = self.engine.command_snapshot(&pending.id, false);
            if command.is_null() {
                return Err(CommandFailure::Unavailable);
            }
            let now = Instant::now();
            let pickup_deadline = if web_read && command["claimed_agent_id"].is_null() {
                let wall_now = now_seconds();
                match self
                    .engine
                    .pending_pickup(&pending.id, wall_now, now >= deadline)
                {
                    PendingPickup::Withdrawn => {
                        pending.id.clear();
                        return Err(CommandFailure::Undelivered);
                    }
                    PendingPickup::WaitUntil(expiry) => {
                        let remaining = bounded_pickup_wait_secs(
                            expiry - wall_now,
                            crate::desktop_domain::config::connected_window_s(),
                        );
                        Some(now + Duration::from_secs_f64(remaining))
                    }
                    PendingPickup::ObserveCompletion => None,
                }
            } else {
                None
            };
            if !completion_owned && now >= deadline {
                return Err(CommandFailure::Unavailable);
            }
            if command["settled"] == true {
                return command["error"]
                    .is_null()
                    .then(|| command["result"].take())
                    .ok_or(CommandFailure::Unavailable);
            }
            let wait_until = if completion_owned && command["delivery_acknowledged"] == true {
                let window =
                    Duration::from_secs_f64(crate::desktop_domain::config::connected_window_s());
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
                return Err(CommandFailure::Unavailable);
            }
            let wake_at = pickup_deadline.map_or(wait_until, |pickup| pickup.min(wait_until));
            let _ = timeout_at(wake_at, notified).await;
        }
    }
}

fn bounded_pickup_wait_secs(remaining: f64, connected_window_s: f64) -> f64 {
    let cap = if connected_window_s.is_finite() {
        connected_window_s.max(0.0)
    } else {
        0.0
    };
    if remaining.is_finite() {
        remaining.clamp(0.0, cap)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_pickup_wait_secs_clamps_negative_and_non_finite_values() {
        for bad in [-10.0, -0.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let secs = bounded_pickup_wait_secs(bad, 15.0);
            assert_eq!(secs, 0.0, "expected 0.0 for {bad}");
            let _ = Duration::from_secs_f64(secs);
        }
        assert_eq!(bounded_pickup_wait_secs(3.5, 15.0), 3.5);
        assert_eq!(bounded_pickup_wait_secs(100.0, 15.0), 15.0);
        assert_eq!(bounded_pickup_wait_secs(3.5, f64::NAN), 0.0);
    }
}
