//! MCP tool and stdio bridge for a trusted actor-bound environment SDK binding.

use crate::jobs::{JobProviders, JobService};
use crate::repository::{error, Actor, OperationRepository};
use crate::service::{EnvironmentProviders, EnvironmentService};
pub use rmcp::model::RequestId as EnvironmentCallId;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, InitializeResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    Tool, ToolAnnotations, ToolsCapability,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tofu_ops_tools::environments::contracts::canonical;
use tofu_ops_tools::environments::schemas::{mcp_filter_schemas, mcp_validate_invoke};
use tofu_ops_tools::error::RpcResult;
use tokio::sync::Notify;

type Authorize = dyn Fn(&Actor, &EnvironmentCallId, &str, &Value) -> RpcResult<bool> + Send + Sync;
type Cleanup = dyn Fn() + Send + Sync;

pub struct McpBinding {
    actor: Actor,
    repository: Arc<dyn OperationRepository>,
    environments: Option<Arc<dyn EnvironmentProviders>>,
    jobs: Option<Arc<dyn JobProviders>>,
    authorize: Option<Arc<Authorize>>,
    close: Option<Arc<Cleanup>>,
}

impl McpBinding {
    pub fn new(actor: Actor, repository: Arc<dyn OperationRepository>) -> Self {
        Self {
            actor,
            repository,
            environments: None,
            jobs: None,
            authorize: None,
            close: None,
        }
    }

    pub fn with_environments(mut self, providers: Arc<dyn EnvironmentProviders>) -> Self {
        self.environments = Some(providers);
        self
    }

    pub fn with_jobs(mut self, providers: Arc<dyn JobProviders>) -> Self {
        self.jobs = Some(providers);
        self
    }

    /// The gateway consumes its approval for this binding, protocol call ID, tool and exact validated arguments.
    pub fn with_approval(
        mut self,
        authorize: impl Fn(&Actor, &EnvironmentCallId, &str, &Value) -> RpcResult<bool>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.authorize = Some(Arc::new(authorize));
        self
    }

    pub fn with_cleanup(mut self, close: impl Fn() + Send + Sync + 'static) -> Self {
        self.close = Some(Arc::new(close));
        self
    }

    fn services(&self) -> Value {
        json!({
            "has_env_service":self.environments.is_some(),
            "has_job_service":self.jobs.is_some(),
            "has_project_root":cfg!(target_os = "linux"),
        })
    }

    pub fn schemas(&self) -> RpcResult<Value> {
        mcp_filter_schemas(&self.services())
    }

    /// Invoke a local read or plan when no trusted call identity was assigned.
    pub fn invoke(
        &self,
        name: &str,
        arguments: &Value,
        cancelled: impl Fn() -> bool,
    ) -> RpcResult<Value> {
        self.invoke_inner(None, name, arguments, cancelled)
    }

    /// Invoke an operation with the identity supplied by the trusted gateway.
    pub fn invoke_for_call(
        &self,
        call_id: &EnvironmentCallId,
        name: &str,
        arguments: &Value,
        cancelled: impl Fn() -> bool,
    ) -> RpcResult<Value> {
        self.invoke_inner(Some(call_id), name, arguments, cancelled)
    }

    fn invoke_inner(
        &self,
        call_id: Option<&EnvironmentCallId>,
        name: &str,
        arguments: &Value,
        cancelled: impl Fn() -> bool,
    ) -> RpcResult<Value> {
        let mut request = self.services();
        request["name"] = json!(name);
        request["arguments"] = arguments.clone();
        let invocation = mcp_validate_invoke(&request)?;
        if cancelled() {
            return Err(error(
                "operation_cancelled",
                "Environment tool call was cancelled",
            ));
        }
        let args = &invocation["args"];
        let field = |name| args[name].as_str().unwrap_or_default();
        let actor = &self.actor;
        let approve = |authorized_actor: &Actor, digest: &str| match (&self.authorize, call_id) {
            (Some(approval), Some(call_id)) if digest == field("plan_hash") && !cancelled() => {
                approval(authorized_actor, call_id, name, args)
            }
            _ => Ok(false),
        };
        let result = match invocation["service_kind"].as_str() {
            Some("environment") => {
                let providers = self.environments.as_deref().ok_or_else(unavailable)?;
                let service = EnvironmentService::new(self.repository.as_ref(), providers);
                match name {
                    "environment_catalog" => {
                        service.catalog(actor, field("provider"), field("project"), field("query"))
                    }
                    "environment_plan" => {
                        service.plan(actor, field("provider"), &args["spec"], field("request_id"))
                    }
                    "environment_status" => service.status(actor, field("operation_id")),
                    "environment_apply" => service.apply(
                        actor,
                        field("operation_id"),
                        field("plan_hash"),
                        &args["plan"],
                        approve,
                    ),
                    _ => Err(unavailable()),
                }
            }
            Some("job") => {
                let providers = self.jobs.as_deref().ok_or_else(unavailable)?;
                let service = JobService::new(self.repository.as_ref(), providers);
                match name {
                    "compute_catalog" => service.catalog(actor, field("provider")),
                    "compute_plan" => {
                        service.plan(actor, field("provider"), &args["spec"], field("request_id"))
                    }
                    "compute_status" => service.status(actor, field("operation_id")),
                    "compute_submit" => service.submit(
                        actor,
                        field("operation_id"),
                        field("plan_hash"),
                        &args["plan"],
                        approve,
                        || Ok(!cancelled()),
                    ),
                    "compute_cancel" => service.cancel(
                        actor,
                        field("operation_id"),
                        field("plan_hash"),
                        &args["plan"],
                        approve,
                    ),
                    #[cfg(target_os = "linux")]
                    "compute_collect" => service.collect(actor, field("operation_id")),
                    _ => Err(unavailable()),
                }
            }
            _ => Err(unavailable()),
        }?;
        canonical(&json!({"value":result}))?;
        Ok(result)
    }
}

fn unavailable() -> tofu_ops_tools::error::RpcError {
    error(
        "tool_unavailable",
        "Operation is not configured for this MCP binding",
    )
}

#[derive(Clone)]
pub struct EnvironmentMcp {
    binding: Arc<McpBinding>,
    calls: Arc<ActiveCalls>,
}

struct ActiveCalls {
    state: Mutex<CallState>,
    drained: Notify,
}

struct CallState {
    open: bool,
    active: usize,
}

struct Invocation(Arc<ActiveCalls>);

impl Drop for Invocation {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().expect("environment calls");
        state.active -= 1;
        if !state.open && state.active == 0 {
            self.0.drained.notify_one();
        }
    }
}

impl EnvironmentMcp {
    pub fn new(binding: McpBinding) -> Self {
        Self {
            binding: Arc::new(binding),
            calls: Arc::new(ActiveCalls {
                state: Mutex::new(CallState {
                    open: true,
                    active: 0,
                }),
                drained: Notify::new(),
            }),
        }
    }

    fn enter(&self) -> Option<Invocation> {
        let mut state = self.calls.state.lock().expect("environment calls");
        if !state.open {
            return None;
        }
        state.active += 1;
        Some(Invocation(self.calls.clone()))
    }

    async fn drain(self) -> Result<(), String> {
        {
            let mut state = self.calls.state.lock().expect("environment calls");
            state.open = false;
        }
        loop {
            if self.calls.state.lock().expect("environment calls").active == 0 {
                break;
            }
            self.calls.drained.notified().await;
        }
        if let Some(close) = self.binding.close.clone() {
            tokio::task::spawn_blocking(move || close())
                .await
                .map_err(|_| "Environment MCP cleanup failed".to_owned())?;
        }
        Ok(())
    }
}

fn external_write(name: &str) -> bool {
    matches!(
        name,
        "environment_apply" | "compute_submit" | "compute_cancel"
    )
}

impl ServerHandler for EnvironmentMcp {
    fn get_info(&self) -> InitializeResult {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(ToolsCapability::default());
        InitializeResult::new(capabilities).with_server_info(Implementation::new(
            "tofu-environments-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let specs = self.binding.schemas().map_err(|_| {
            ErrorData::internal_error("Environment tool schemas are unavailable", None)
        })?;
        let mut tools = Vec::new();
        for spec in specs.as_array().into_iter().flatten() {
            let function = &spec["function"];
            let name = function["name"].as_str().unwrap_or_default();
            let description = function["description"].as_str().unwrap_or_default();
            let schema = function["parameters"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            let mut tool =
                Tool::new_with_raw(name.to_owned(), Some(description.to_owned().into()), schema);
            let mut hints = ToolAnnotations::default();
            hints.read_only_hint = Some(name.ends_with("_status") || name.ends_with("_catalog"));
            hints.destructive_hint = Some(external_write(name));
            hints.idempotent_hint = Some(false);
            hints.open_world_hint = Some(true);
            tool.annotations = Some(hints);
            tools.push(tool);
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let invocation = self
            .enter()
            .ok_or_else(|| ErrorData::internal_error("Environment MCP is closing", None))?;
        let binding = self.binding.clone();
        let name = request.name.into_owned();
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let call_id = context.id;
        let token = context.ct;
        let is_write = external_write(&name);
        let outcome = tokio::task::spawn_blocking(move || {
            let _invocation = invocation;
            binding.invoke_for_call(&call_id, &name, &arguments, || token.is_cancelled())
        })
        .await;
        let (value, is_error) = match outcome {
            Ok(Ok(value)) => (value, false),
            Ok(Err(problem)) => (
                json!({
                    "ok":false,"code":problem.code.as_deref().unwrap_or("operation_failed"),
                    "uncertain":problem.details.as_ref().is_some_and(|details| details["uncertain"] == true),
                }),
                true,
            ),
            Err(_) => (
                json!({"ok":false,"code":"operation_failed","uncertain":is_write}),
                true,
            ),
        };
        let content = vec![ContentBlock::text(value.to_string())];
        let mut result = if is_error {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        result.structured_content = Some(value);
        Ok(result.into())
    }
}

/// Serve one configured actor and join in-flight calls before owned cleanup.
pub async fn serve_stdio(binding: McpBinding) -> Result<(), String> {
    let server = EnvironmentMcp::new(binding);
    let transport = server.clone().serve(rmcp::transport::stdio()).await;
    let result = match transport {
        Ok(service) => service
            .waiting()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let drained = server.drain().await;
    result.and(drained)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::MemoryRepository;
    use crate::service::{EnvironmentProvider, ReadStage, WriteFailure, WriteReceipt, WriteStage};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct Provider {
        writes: AtomicUsize,
        entered: Notify,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl EnvironmentProviders for Provider {
        fn resolve(&self, _: &Actor, provider: &str) -> RpcResult<&dyn EnvironmentProvider> {
            if provider == "fixture" {
                Ok(self)
            } else {
                Err(unavailable())
            }
        }
    }

    impl EnvironmentProvider for Provider {
        fn operation_timeout(&self) -> Duration {
            Duration::from_secs(20)
        }

        fn catalog(&self, _: &Actor, project: &str, query: &str) -> RpcResult<Value> {
            Ok(json!({"project":project,"query":query,"items":[]}))
        }

        fn validate(&self, _: &Actor, _: &Value) -> RpcResult<Value> {
            Ok(json!({"provider_revision":"verified"}))
        }

        fn apply(
            &self,
            actor: &Actor,
            _: &str,
            _: &Value,
            stage: WriteStage<'_>,
        ) -> Result<WriteReceipt, WriteFailure> {
            assert_eq!(actor.owner_id(), 7);
            assert_eq!(actor.tenant_id(), "3");
            assert!(matches!(stage, WriteStage::CreateImage));
            self.writes.fetch_add(1, Ordering::SeqCst);
            if let Some(release) = self.release.lock().unwrap().take() {
                self.entered.notify_one();
                release.recv().unwrap();
            }
            Ok(WriteReceipt::Image("owned-image".into()))
        }

        fn observe(&self, _: &Actor, _: &str, _: &Value, _: ReadStage<'_>) -> RpcResult<Value> {
            Err(unavailable())
        }
    }

    fn plan_args() -> Value {
        json!({
            "provider":"fixture","request_id":"native-mcp",
            "spec":{
                "profile":"project_development","project":"project",
                "image":{"base":"base:1","name":"demo","instructions":"RUN true","context":"."},
                "workspace":{"name":"demo","cpu":1,"memory_gib":2},
            }
        })
    }

    fn arguments(name: &str, value: &Value) -> CallToolRequestParams {
        CallToolRequestParams::new(name.to_owned())
            .with_arguments(value.as_object().unwrap().clone())
    }

    #[test]
    fn a_binding_without_an_approval_policy_refuses_provider_writes() {
        let project = tempfile::tempdir().unwrap();
        let actor = Actor::new(7, "3".into(), project.path()).unwrap();
        let provider = Arc::new(Provider::default());
        let binding = McpBinding::new(actor, Arc::new(MemoryRepository::default()))
            .with_environments(provider.clone());
        let plan = binding
            .invoke("environment_plan", &plan_args(), || false)
            .unwrap();
        let arguments = json!({
            "operation_id":plan["operation_id"],"plan_hash":plan["plan_hash"],"plan":plan["plan"],
        });
        let error = binding
            .invoke("environment_apply", &arguments, || false)
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("approval_required"));
        assert_eq!(provider.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn approval_is_bound_to_the_exact_typed_call_and_consumed_once() {
        let project = tempfile::tempdir().unwrap();
        let actor = Actor::new(7, "3".into(), project.path()).unwrap();
        let provider = Arc::new(Provider::default());
        let binding = McpBinding::new(actor, Arc::new(MemoryRepository::default()))
            .with_environments(provider.clone());
        let plan = binding
            .invoke("environment_plan", &plan_args(), || false)
            .unwrap();
        let args = json!({
            "operation_id":plan["operation_id"], "plan_hash":plan["plan_hash"], "plan":plan["plan"],
        });
        let exact_arguments = args.clone();
        let unused = std::sync::atomic::AtomicBool::new(true);
        let binding = binding.with_approval(move |actor, id, name, arguments| {
            Ok(actor.owner_id() == 7
                && actor.tenant_id() == "3"
                && id == &EnvironmentCallId::Number(42)
                && name == "environment_apply"
                && arguments == &exact_arguments
                && unused.swap(false, Ordering::AcqRel))
        });
        let invoke = |id| binding.invoke_for_call(&id, "environment_apply", &args, || false);
        let anonymous = binding
            .invoke("environment_apply", &args, || false)
            .unwrap_err();
        assert_eq!(anonymous.code.as_deref(), Some("approval_required"));
        for other in [
            EnvironmentCallId::String("42".into()),
            EnvironmentCallId::Number(43),
        ] {
            let error = invoke(other).unwrap_err();
            assert_eq!(error.code.as_deref(), Some("approval_required"));
        }
        assert_eq!(provider.writes.load(Ordering::SeqCst), 0);
        let current = EnvironmentCallId::Number(42);
        assert_eq!(invoke(current.clone()).unwrap()["phase"], "image_created");
        let second = invoke(current).unwrap_err();
        assert_eq!(second.code.as_deref(), Some("approval_required"));
        assert_eq!(provider.writes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mcp_transport_checks_owner_approval_and_waits_for_inflight_calls() {
        let project = tempfile::tempdir().unwrap();
        let actor = Actor::new(7, "3".into(), project.path()).unwrap();
        let provider = Arc::new(Provider::default());
        let approvals = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let approved = approvals.clone();
        let cleanup = closed.clone();
        let (release, wait) = std::sync::mpsc::channel();
        *provider.release.lock().unwrap() = Some(wait);
        let binding = McpBinding::new(actor, Arc::new(MemoryRepository::default()))
            .with_environments(provider.clone())
            .with_approval(move |actor, call_id, name, arguments| {
                assert!(matches!(call_id, EnvironmentCallId::Number(_)));
                assert_eq!(actor.owner_id(), 7);
                assert_eq!(actor.tenant_id(), "3");
                assert_eq!(name, "environment_apply");
                assert!(arguments["plan_hash"].is_string());
                Ok(approved.fetch_add(1, Ordering::SeqCst) == 0)
            })
            .with_cleanup(move || {
                cleanup.fetch_add(1, Ordering::SeqCst);
            });

        let server = EnvironmentMcp::new(binding);
        let (server_io, client_io) = tokio::io::duplex(16 * 1024);
        let (host, client) = tokio::join!(
            server.clone().serve(tokio::io::split(server_io)),
            ().serve(tokio::io::split(client_io)),
        );
        let host = host.unwrap();
        let client = client.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.len(), 4);
        assert!(tools
            .iter()
            .all(|tool| tool.name.starts_with("environment_")));

        let mut forged_owner = plan_args();
        forged_owner["owner_id"] = json!(8);
        let denied = client
            .call_tool(arguments("environment_plan", &forged_owner))
            .await
            .unwrap();
        assert_eq!(denied.is_error, Some(true));
        assert_eq!(
            denied.structured_content.unwrap()["code"],
            "invalid_arguments"
        );

        let plan = client
            .call_tool(arguments("environment_plan", &plan_args()))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        let args = json!({
            "operation_id":plan["operation_id"],"plan_hash":plan["plan_hash"],"plan":plan["plan"],
        });
        let mut changed = args.clone();
        changed["plan"]["spec"]["workspace"]["cpu"] = json!(2);
        let denied = client
            .call_tool(arguments("environment_apply", &changed))
            .await
            .unwrap();
        assert_eq!(denied.is_error, Some(true));
        assert_eq!(
            denied.structured_content.unwrap()["code"],
            "approval_scope_changed"
        );
        assert_eq!(approvals.load(Ordering::SeqCst), 0);

        let peer = client.peer().clone();
        let applying =
            tokio::spawn(
                async move { peer.call_tool(arguments("environment_apply", &args)).await },
            );
        tokio::time::timeout(Duration::from_secs(10), provider.entered.notified())
            .await
            .unwrap();
        let closing = tokio::spawn(server.clone().drain());
        tokio::time::timeout(Duration::from_secs(10), async {
            while server.calls.state.lock().unwrap().open {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            closed.load(Ordering::SeqCst),
            0,
            "cleanup ran during an authorized write"
        );

        release.send(()).unwrap();
        let result = applying.await.unwrap().unwrap();
        assert_eq!(result.structured_content.unwrap()["phase"], "image_created");
        closing.await.unwrap().unwrap();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(provider.writes.load(Ordering::SeqCst), 1);
        client.cancel().await.unwrap();
        host.waiting().await.unwrap();
    }
}
