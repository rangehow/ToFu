//! Docker provider using the shared recipe, ownership and reconciliation contracts.

use crate::repository::{error, Actor};
use crate::service::{
    EnvironmentProvider, EnvironmentProviders, ReadStage, WriteFailure, WriteReceipt, WriteStage,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tofu_ops_tools::environments::docker::DOCKER_READINESS_BODY_BYTES;
use tofu_ops_tools::environments::docker::{
    docker_check_owned_labels, docker_image_tag, docker_parse_catalog,
    docker_parse_workspace_status, docker_prepare_build, docker_reconcile_phase, docker_validate,
    docker_validate_probe_payload, docker_workspace_argv,
};
use tofu_ops_tools::error::{RpcError, RpcResult};
use tofu_runtime::process_supervisor::{
    execute_with_output_limit, Error as SupervisorError, Request,
};

pub trait DockerTransport: Send + Sync {
    fn executable(&self) -> &Path;
    fn timeout(&self) -> Duration;
    fn cancelled(&self) -> bool;
    fn run(&self, directory: &Path, args: &[String]) -> Result<String, WriteFailure>;
    /// Fetch the verified loopback endpoint through the deployment's network authority.
    fn readiness(&self, url: &str, maximum: usize) -> RpcResult<Vec<u8>>;
}

type ReadinessProbe = dyn Fn(&str, usize) -> RpcResult<Vec<u8>> + Send + Sync;
type Cancelled = dyn Fn() -> bool + Send + Sync;

pub struct DockerCli {
    pub executable: PathBuf,
    pub worker: PathBuf,
    pub socket: PathBuf,
    pub environment: BTreeMap<String, String>,
    pub operation_timeout: Duration,
    pub output_limit: usize,
    pub cancelled: Box<Cancelled>,
    pub probe: Box<ReadinessProbe>,
}

impl DockerTransport for DockerCli {
    fn executable(&self) -> &Path {
        &self.executable
    }

    fn timeout(&self) -> Duration {
        self.operation_timeout
    }

    fn cancelled(&self) -> bool {
        (self.cancelled)()
    }

    fn run(&self, directory: &Path, args: &[String]) -> Result<String, WriteFailure> {
        let executable = self
            .executable
            .to_str()
            .ok_or_else(|| rejected("provider_unavailable"))?;
        if !self.executable.is_absolute() || !self.socket.is_absolute() {
            return Err(rejected("provider_unavailable"));
        }
        let socket = self
            .socket
            .to_str()
            .ok_or_else(|| rejected("provider_unavailable"))?;
        let mut arguments = vec!["--host".into(), format!("unix://{socket}")];
        arguments.extend_from_slice(args);
        let result = execute_with_output_limit(
            &self.worker,
            &Request {
                executable: executable.into(),
                arguments,
                directory: directory.to_owned(),
                environment: self.environment.clone(),
                stdout_bytes: self.output_limit,
                stderr_bytes: self.output_limit,
                timeout: self.operation_timeout,
                termination_grace: Duration::ZERO,
                poll_interval: Duration::from_millis(100),
                config_bytes: usize::MAX - 1,
                limits: None,
            },
            self.output_limit,
            &self.cancelled,
        )
        .map_err(|problem| match problem {
            SupervisorError::InvalidRequest => rejected("provider_unavailable"),
            SupervisorError::StoppedBeforeLaunch => rejected("cancelled"),
            _ => uncertain("external_outcome_unknown"),
        })?;
        if result.metadata["exit_code"].as_i64() != Some(0)
            || result.metadata["timed_out"] == true
            || result.metadata["cancelled"] == true
            || result.metadata["output_limit"] == true
        {
            return Err(uncertain("external_outcome_unknown"));
        }
        String::from_utf8(result.stdout).map_err(|_| uncertain("provider_protocol"))
    }

    fn readiness(&self, url: &str, maximum: usize) -> RpcResult<Vec<u8>> {
        (self.probe)(url, maximum)
    }
}

pub struct DockerProvider<T> {
    transport: T,
    context_bytes: u64,
    context_files: usize,
}

impl<T: DockerTransport> DockerProvider<T> {
    pub fn new(transport: T, context_bytes: u64, context_files: usize) -> Self {
        Self {
            transport,
            context_bytes,
            context_files,
        }
    }

    fn read(&self, actor: &Actor, argv: &[String]) -> RpcResult<String> {
        self.transport
            .run(actor.project_root(), argv)
            .map_err(|failure| {
                error(
                    failure.code,
                    "The Docker daemon did not confirm the requested read",
                )
            })
    }

    fn inspect(&self, actor: &Actor, kind: &str, identity: &str) -> RpcResult<Value> {
        let text = self.read(
            actor,
            &[kind.into(), "inspect".into(), "--".into(), identity.into()],
        )?;
        let mut rows: Vec<Value> = serde_json::from_str(&text)
            .map_err(|_| error("provider_protocol", "Invalid Docker inspection result"))?;
        if rows.len() != 1 || !rows[0].is_object() {
            return Err(error("provider_protocol", "Expected one Docker resource"));
        }
        Ok(rows.remove(0))
    }

    fn check_labels(&self, actor: &Actor, operation: &str, item: &Value) -> RpcResult<()> {
        docker_check_owned_labels(&json!({
            "item":item,"owner_scope":actor.scope(),"operation_id":operation,
            "error_message":"Docker resource does not match approved owner and operation",
        }))?;
        Ok(())
    }

    fn build(
        &self,
        actor: &Actor,
        operation: &str,
        specification: &Value,
        image: &str,
        admission: &Value,
    ) -> Result<(), WriteFailure> {
        let staging = tempfile::tempdir().map_err(|_| rejected("staging_unavailable"))?;
        let context = staging.path().join("context");
        std::fs::create_dir(&context).map_err(|_| rejected("staging_unavailable"))?;
        let prepared = docker_prepare_build(&json!({
            "project_root":actor.project_root(),"spec":specification,"staging_dir":context,
            "expected_sha256":admission["context_sha256"],"copy_limit":self.context_bytes,
            "context_byte_limit":self.context_bytes,"context_file_limit":self.context_files,
            "operation_id":operation,"owner_scope":actor.scope(),"image_id":image,
            "cwd":actor.project_root(),
        }))
        .map_err(reject_rpc)?;
        let recipe = staging.path().join("Dockerfile");
        let contents = prepared["dockerfile"]
            .as_str()
            .ok_or_else(|| rejected("provider_protocol"))?;
        std::fs::write(&recipe, contents).map_err(|_| rejected("staging_unavailable"))?;
        let mut argv = as_argv(&prepared)?;
        let position = argv
            .iter()
            .position(|argument| argument == "--file")
            .and_then(|index| index.checked_add(1))
            .ok_or_else(|| rejected("provider_protocol"))?;
        let destination = argv
            .get_mut(position)
            .ok_or_else(|| rejected("provider_protocol"))?;
        *destination = recipe
            .to_str()
            .ok_or_else(|| rejected("staging_unavailable"))?
            .into();
        self.transport.run(actor.project_root(), &argv)?;
        Ok(())
    }

    fn workspace_status(
        &self,
        actor: &Actor,
        operation: &str,
        spec: &Value,
        workspace: &str,
    ) -> RpcResult<Value> {
        let item = self.inspect(actor, "container", workspace)?;
        let parsed = docker_parse_workspace_status(&json!({
            "item":item,"spec":spec,"workspace_id":workspace,
            "owner_scope":actor.scope(),"operation_id":operation,
        }))?;
        if parsed["state"] != "needs_probe" {
            return Ok(parsed);
        }
        self.require_active()?;
        let url = parsed["probe_url"]
            .as_str()
            .ok_or_else(|| error("provider_protocol", "Docker readiness endpoint is missing"))?;
        let Ok(body) = self.transport.readiness(url, DOCKER_READINESS_BODY_BYTES) else {
            return Ok(json!({"state":"waiting"}));
        };
        if body.len() > DOCKER_READINESS_BODY_BYTES {
            return Ok(json!({"state":"waiting"}));
        }
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.encode(body);
        if docker_validate_probe_payload(&json!({"raw_b64":bytes}))? == true {
            return Ok(json!({"state":"ready","connection":parsed["connection"]}));
        }
        Ok(json!({"state":"waiting"}))
    }

    fn require_active(&self) -> RpcResult<()> {
        if self.transport.cancelled() {
            return Err(error(
                "cancelled",
                "The Docker operation was stopped before dispatch",
            ));
        }
        Ok(())
    }
}

impl<T: DockerTransport> EnvironmentProviders for DockerProvider<T> {
    fn resolve(&self, _: &Actor, provider: &str) -> RpcResult<&dyn EnvironmentProvider> {
        if provider != "docker" {
            return Err(error(
                "provider_unavailable",
                "Docker provider is not selected",
            ));
        }
        Ok(self)
    }
}

impl<T: DockerTransport> EnvironmentProvider for DockerProvider<T> {
    fn operation_timeout(&self) -> Duration {
        self.transport.timeout()
    }

    fn catalog(&self, actor: &Actor, _: &str, query: &str) -> RpcResult<Value> {
        let argv = [
            "image",
            "ls",
            "--no-trunc",
            "--digests",
            "--format",
            "{{json .}}",
        ]
        .map(str::to_owned);
        let raw = self.read(actor, &argv)?;
        docker_parse_catalog(&json!({"raw":raw,"query":query}))
    }

    fn validate(&self, actor: &Actor, specification: &Value) -> RpcResult<Value> {
        self.require_active()?;
        let admission = docker_validate(&json!({
            "project_root":actor.project_root(),"spec":specification,"executable":self.transport.executable(),
            "context_byte_limit":self.context_bytes,"context_file_limit":self.context_files,
            "cwd":actor.project_root(),
        }))?;
        self.require_active()?;
        Ok(admission)
    }

    fn apply(
        &self,
        actor: &Actor,
        operation: &str,
        spec: &Value,
        stage: WriteStage<'_>,
    ) -> Result<WriteReceipt, WriteFailure> {
        self.require_active().map_err(reject_rpc)?;
        match stage {
            WriteStage::CreateImage => {
                let image = docker_image_tag(&json!({"spec":spec,"operation_id":operation}))
                    .map_err(reject_rpc)?;
                let image = image
                    .as_str()
                    .ok_or_else(|| rejected("provider_protocol"))?;
                Ok(WriteReceipt::Image(image.into()))
            }
            WriteStage::StartBuild { image, admission } => {
                self.build(actor, operation, spec, image, admission)?;
                Ok(WriteReceipt::BuildStarted)
            }
            WriteStage::CreateWorkspace { image } => {
                let inspected = self.inspect(actor, "image", image).map_err(reject_rpc)?;
                let prepared = docker_workspace_argv(&json!({
                    "image":inspected,"spec":spec,"owner_scope":actor.scope(),
                    "operation_id":operation,"cwd":actor.project_root(),
                }))
                .map_err(reject_rpc)?;
                let id = self
                    .transport
                    .run(actor.project_root(), &as_argv(&prepared)?)?;
                let id = id.trim();
                if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(uncertain("provider_protocol"));
                }
                Ok(WriteReceipt::Workspace(id.into()))
            }
            WriteStage::ActivateWorkspace { workspace } => {
                let item = self
                    .inspect(actor, "container", workspace)
                    .map_err(reject_rpc)?;
                self.check_labels(actor, operation, &item)
                    .map_err(reject_rpc)?;
                self.transport.run(
                    actor.project_root(),
                    &["start".into(), "--".into(), workspace.into()],
                )?;
                Ok(WriteReceipt::Activated(true))
            }
        }
    }

    fn observe(
        &self,
        actor: &Actor,
        operation: &str,
        spec: &Value,
        stage: ReadStage<'_>,
    ) -> RpcResult<Value> {
        match stage {
            ReadStage::Build { image } => {
                let item = self.inspect(actor, "image", image)?;
                self.check_labels(actor, operation, &item)?;
                Ok(json!({"state":"ready"}))
            }
            ReadStage::Activation { workspace } => {
                self.workspace_status(actor, operation, spec, workspace)
            }
            ReadStage::Reconcile { record } => {
                let lookup = docker_reconcile_phase(&json!({"mode":"plan","record":record}))?;
                let Some(kind) = lookup["kind"].as_str() else {
                    return Ok(Value::Null);
                };
                let identity = lookup["identity"].as_str().ok_or_else(|| {
                    error(
                        "provider_protocol",
                        "Missing Docker reconciliation identity",
                    )
                })?;
                let Ok(item) = self.inspect(actor, kind, identity) else {
                    return Ok(Value::Null);
                };
                docker_reconcile_phase(&json!({
                    "mode":"evaluate","origin":lookup["origin"],"item":item,
                    "owner_scope":actor.scope(),"operation_id":operation,"identity":identity,
                }))
            }
        }
    }
}

fn as_argv(value: &Value) -> Result<Vec<String>, WriteFailure> {
    value["argv"]
        .as_array()
        .ok_or_else(|| rejected("provider_protocol"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| rejected("provider_protocol"))
        })
        .collect()
}

fn rejected(code: &'static str) -> WriteFailure {
    WriteFailure {
        code,
        uncertain: false,
    }
}

fn uncertain(code: &'static str) -> WriteFailure {
    WriteFailure {
        code,
        uncertain: true,
    }
}

fn reject_rpc(problem: RpcError) -> WriteFailure {
    let code = match problem.code.as_deref() {
        Some("cancelled") => "cancelled",
        Some("context_changed") => "context_changed",
        Some("context_budget") => "context_budget",
        Some("context_symlink") => "context_symlink",
        Some("context_special_file") => "context_special_file",
        Some("invalid_recipe") => "invalid_recipe",
        Some("invalid_mount") => "invalid_mount",
        Some("foreign_resource") => "foreign_resource",
        Some("provider_protocol") => "provider_protocol",
        _ => "provider_rejected",
    };
    rejected(code)
}
