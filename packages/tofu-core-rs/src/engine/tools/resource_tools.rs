//! Resource lookup and unapproved registration drafts for ordinary chat.

pub(super) mod colab;
pub(super) mod storage;

use super::storage_tools::{storage_err_run, StorageToolContext};
use super::ProductionToolPort;
use crate::engine::types::ToolRun;
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::changes::{
    change_key, select_paired_node, valid_change_id, ChangeIntent, ChangeRecord, DraftRequest,
    NamedServiceMoveRequest, PairedWorkspaceRequest, PairedWorkspaceReview, Settlement, NAMESPACE,
};
use tofu_resource_fabric::workspace_mutation::WorkspaceMutationRequest;
use tofu_resource_fabric::{
    inventory::NativeNodeProjection,
    migration::selection::WorkspaceMoveSelection,
    placement_advice, registered,
    workspace::binding_uri,
    workspace_file::{FilePrefix, WorkspaceFileRequest, WorkspaceReadRequest},
    NodeId,
};

const DESCRIPTION: &str =
    "Find registered resources by name, ID, category, or address—including paired nodes, GPUs, Google Colab status/allocations, native cloud drives (Baidu Netdisk 百度网盘, Quark Drive 夸克网盘, Aliyun Drive 阿里云盘, 123Pan, Nutstore 坚果云, AList/OpenList, Google Drive, OneDrive, Dropbox, WebDAV, S3/OSS/COS/R2, Rclone, NAS), knowledge/note/code/database resources from the Resource Hub, workspaces, and network endpoints. Use resource_storage with a cloud drive's resource_id to list, search, read, write, or mkdir files directly. Use resource_execute directly to run Python/GPU cells on connected Google Colab (allocation_id is optional). Use review_id alone to read a saved approval receipt. Use observations for compute, storage, toolchain, and network evidence from Home or a paired node. Set discoveries to find advertised directories and named services. To run in a registered workspace, pass its name directly to run_command. For a workspace, use the returned binding URI with list_files. Read an HTTP service by its tofu://service address with web_fetch.";

fn execution_schema() -> Value {
    json!({
        "type":"object",
        "properties":{
            "allocation_id":{"type":"string","description":"Optional ready Colab allocation ID (rch-...). Omit to automatically reuse or provision a connected Google Colab runtime."},
            "requirements":{
                "type":"object",
                "description":"Optional hardware preference when auto-allocating a Colab runtime.",
                "properties":{
                    "variant":{"type":"string","enum":["VARIANT_CPU","VARIANT_GPU","VARIANT_TPU"]},
                    "accelerator":{"type":"string","description":"Optional accelerator such as T4, L4, A100."},
                    "shape":{"type":"string","enum":["SHAPE_STANDARD","SHAPE_HIGHMEM"]}
                },
                "additionalProperties":false
            },
            "code":{"type":"string","description":"Python source for one cell. Print results you want to see."},
            "run_id":{"type":"string","description":"An existing run to check or fetch an output from."},
            "inputs":{
                "type":"array","description":"Home files to copy into the run before code starts.",
                "items":{"type":"object","properties":{
                    "path":{"type":"string","description":"Path relative to the current Home project."},
                    "name":{"type":"string","description":"Optional path relative to the Colab run. Defaults to path."}
                },"required":["path"],"additionalProperties":false}
            },
            "download":{"type":"object","description":"Copy one Colab output back to Home. Supply run_id.",
                "properties":{
                    "path":{"type":"string","description":"File relative to the Colab run directory."},
                    "to":{"type":"string","description":"Destination relative to the current Home project."}
                },
                "required":["path","to"],"additionalProperties":false
            }
        },
        "additionalProperties":false
    })
}

fn query_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Part of a resource ID, name, type, or node name."},
            "review_id": {"type": "string", "description": "Exact rch- ID from the resource approval. Reads the saved preview and settlement. Use by itself."},
            "placement": placement_advice::schema(),
            "observations": tofu_resource_fabric::observations::schema(),
            "discoveries": {"type":"boolean","description":"Find directories and named services advertised by paired nodes. Returns registration identities and protocols without requiring an endpoint or granting access."},
            "service_offers": {"type":"boolean","description":"List exact HTTP and TCP endpoints offered by paired nodes, for review before sharing."},
            "http_offers": {"type":"boolean","description":"List only HTTP endpoints offered by paired nodes."},
            "shared_roots_on": {"type":"string","description":"List the current workspace shares advertised by one paired node ID."},
        },
        "additionalProperties": false
    })
}

impl ProductionToolPort {
    pub(super) fn exposes_resource_reviews(&self) -> bool {
        self.tool_schemas.contains_key("resource_change") && self.storage_client.is_some()
    }

    pub(super) fn run_registered_workspace_command(
        &self,
        tool_call_id: &str,
        args: &Value,
        cancel: &super::super::cancel::CancelToken,
    ) -> ToolRun {
        #[cfg(target_os = "linux")]
        {
            use std::{io::Write, net::Shutdown};
            use tofu_resource_fabric::{
                command_services::CommandServices,
                network::relay_socket::{self, WorkspaceDispatch},
                placement_advice::WorkspaceCandidates,
                workspace::{WorkspaceSelector, WORKSPACE_URI_PREFIX},
                workspace_execution::{
                    CommandServiceReviews, WorkspaceExecReply, WorkspaceExecRequest,
                    WorkspaceRequirementInheritance,
                },
            };

            let refuse = |reason: &str| ToolRun::RefusedBeforeEntry {
                reason: reason.into(),
            };
            let Some(endpoint) = self.web_config.home_resources.as_ref() else {
                return refuse("This conversation cannot run commands in registered workspaces.");
            };
            if endpoint.owner != self.owner_user_id {
                return refuse("The Home workspace connection belongs to a different owner.");
            }
            let Some(command) = super::command::requested_command(args) else {
                return refuse("run_command requires command.");
            };
            let background_requested = args["background"] == true;
            let home_only =
                background_requested || args["env"].as_object().is_some_and(|env| !env.is_empty());
            let services = match CommandServices::from_tool(args.get("services")) {
                Ok(services) => services,
                Err(error) => return refuse(&error.to_string()),
            };
            let candidates = args
                .get("workspace_candidates")
                .map(|raw| serde_json::from_value::<WorkspaceCandidates>(raw.clone()))
                .transpose();
            let candidates = match candidates {
                Ok(candidates) => candidates,
                Err(_) => return refuse("Use workspace_candidates with a list of registered workspaces or the value registered."),
            };
            let expose_reviews = self.exposes_resource_reviews()
                && candidates
                    .as_ref()
                    .is_none_or(WorkspaceCandidates::allows_review);
            let (uri, selection) = if candidates.is_some() {
                if args.get("workspace").is_some() || args.get("cwd").is_some() {
                    return refuse("Use workspace_candidates in place of workspace and cwd.");
                }
                (String::new(), None)
            } else if let Some(workspace) = args.get("workspace") {
                let Some(workspace) = workspace.as_str() else {
                    return refuse(
                        "Provide the registered workspace name, ID, or address as a string.",
                    );
                };
                let path = match args.get("cwd") {
                    Some(path) => match path.as_str() {
                        Some(path) if !path.starts_with(WORKSPACE_URI_PREFIX) => Some(path.into()),
                        _ => return refuse(
                            "With workspace, cwd must be a relative directory in that workspace.",
                        ),
                    },
                    None => None,
                };
                (
                    String::new(),
                    Some(WorkspaceSelector {
                        workspace: workspace.into(),
                        path,
                    }),
                )
            } else if let Some(uri) = args["cwd"]
                .as_str()
                .filter(|cwd| cwd.starts_with(WORKSPACE_URI_PREFIX))
            {
                (uri.into(), None)
            } else {
                return refuse("Toolchain requirements apply to registered workspace commands.");
            };
            let runtimes: std::collections::BTreeSet<String> = match args
                .get("runtimes")
                .map(|raw| serde_json::from_value(raw.clone()))
                .transpose()
            {
                Ok(value) => value.unwrap_or_default(),
                Err(_) => return refuse("Provide runtimes as a list of toolchain names."),
            };
            let inherit = WorkspaceRequirementInheritance {
                runtimes: args.get("runtimes").is_none(),
                services: args.get("services").is_none(),
            };
            let home_runtime_path =
                if candidates.is_some() && (inherit.runtimes || !runtimes.is_empty()) {
                    args["env"]["PATH"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| std::env::var("PATH").ok())
                } else {
                    None
                };
            let request = WorkspaceExecRequest {
                services,
                uri,
                selection,
                workspace_candidates: candidates,
                home_runtime_path,
                runtimes,
                inherit,
                command: command.into(),
                home_only,
                timeout_seconds: super::command::requested_timeout(
                    args,
                    self.default_command_timeout,
                )
                .map(|timeout| timeout.as_secs_f64()),
            };
            if let Err(error) = request.validate() {
                return refuse(&error.to_string());
            }
            let Ok(mut stream) = relay_socket::connect(&endpoint.data_dir, self.web_config.timeout)
            else {
                return refuse("The Home resource connection is unavailable.");
            };
            let Ok(mut cancel_stream) = stream.try_clone() else {
                return refuse("The Home resource connection could not be opened.");
            };
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: false };
            }
            if let Err(error) =
                relay_socket::send_workspace_exec(&mut stream, endpoint.owner, &request)
            {
                return refuse(&format!(
                    "The workspace command could not be sent to Home: {error}"
                ));
            }
            let guard = cancel.on_cancel(move || {
                if cancel_stream
                    .write_all(&[relay_socket::WORKSPACE_EXEC_STOP])
                    .is_err()
                {
                    let _ = cancel_stream.shutdown(Shutdown::Both);
                }
            });
            let reply = match relay_socket::receive_workspace_dispatch(stream) {
                Ok(WorkspaceDispatch::Local(directory)) => {
                    drop(guard);
                    if cancel.is_cancelled() {
                        return ToolRun::Cancelled { entered: false };
                    }
                    let inherited = directory.inherited_requirements();
                    if (!request.inherit.runtimes && !inherited.runtimes.is_empty())
                        || (!request.inherit.services && !inherited.services.is_empty())
                    {
                        return refuse("Home returned saved requirements for an explicitly overridden category.");
                    }
                    let background = if background_requested {
                        match super::command_background::Delivery::admit(self, cancel) {
                            Ok(delivery) => Some(delivery),
                            Err(refusal) => return refusal,
                        }
                    } else {
                        None
                    };
                    let scratch = match self.scratch_environment() {
                        Ok(scratch) => scratch,
                        Err(reason) => return ToolRun::RefusedBeforeEntry { reason },
                    };
                    let workspace = directory.workspace_address().map(str::to_owned);
                    let run = super::command::tool_run_command_with_background(
                        super::command::CommandDirectory::Approved {
                            directory,
                            runtimes: &request.runtimes,
                        },
                        self.owner_user_id,
                        &self.task_id,
                        tool_call_id,
                        self.registry.clone(),
                        self.default_command_timeout,
                        scratch,
                        Some(endpoint),
                        self.web_config.timeout,
                        args,
                        cancel,
                        background,
                        expose_reviews,
                        &self.extra_workspace_roots,
                        self.data_root.as_deref(),
                    );
                    return match (workspace, run) {
                        (Some(address), ToolRun::Finished { output, is_error }) => {
                            ToolRun::Finished {
                                output: format!("Node: home\nWorkspace: {address}\n{output}"),
                                is_error,
                            }
                        }
                        (_, run) => run,
                    };
                }
                Ok(WorkspaceDispatch::Remote(reply)) => Ok(reply),
                Err(error) => Err(error),
            };
            match reply {
                Ok(WorkspaceExecReply::Finished { output, .. }) if output.cancelled => {
                    ToolRun::Cancelled { entered: true }
                }
                Ok(WorkspaceExecReply::Stopped { entered }) => ToolRun::Cancelled { entered },
                Ok(WorkspaceExecReply::Finished { node, output, workspace }) => {
                    let mut stderr = output.stderr;
                    if output.truncated {
                        stderr.push_str("\n[Node output truncated]\n");
                    }
                    if let Some(error) = &output.error {
                        stderr.push('\n');
                        stderr.push_str(error);
                    }
                    let result = super::command::CommandOutcome {
                        exit_code: output.exit_code,
                        signal: None,
                        timed_out: output.timed_out,
                        cancelled: output.cancelled,
                        backgrounded: false,
                        background_command_id: None,
                        error_kind: output.error.as_ref().map(|_| "node_command_failed".into()),
                        stdout: match workspace {
                            Some(address) => format!("Node: {node}\nWorkspace: {address}\n{}", output.stdout),
                            None => format!("Node: {node}\n{}", output.stdout),
                        },
                        stderr,
                        pid: None,
                    };
                    ToolRun::Finished { output: result.format_tool_output(command), is_error: result.is_error() }
                }
                Ok(WorkspaceExecReply::Refused { approval, service_reviews, .. })
                    if (approval.is_some() || !service_reviews.is_empty()) && expose_reviews =>
                {
                    if cancel.is_cancelled() {
                        return ToolRun::Cancelled { entered: false };
                    }
                    let reason = CommandServiceReviews(service_reviews).with_workspace_approval(approval.as_ref());
                    ToolRun::RefusedBeforeEntry { reason: reason.to_string() }
                }
                // A paired node can supply refusal prose. Keep it distinct
                // from the structured action emitted only by Home.
                Ok(WorkspaceExecReply::Refused { detail, .. }) => {
                    refuse(&format!("Workspace command was refused: {detail}"))
                }
                Ok(WorkspaceExecReply::Unknown { detail }) => ToolRun::LostAfterEntry { detail },
                Err(_) if request.workspace_candidates.is_some() => ToolRun::LostAfterEntry {
                    detail: "The command has no confirmed result from Home. Inspect the candidate workspaces before repeating it.".into(),
                },
                Err(_) => ToolRun::LostAfterEntry {
                    detail: format!("The command in {} has no confirmed result. Inspect the workspace before repeating it.",
                        request.selection.as_ref().map_or(request.uri.as_str(), |selection| selection.workspace.as_str())),
                },
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (tool_call_id, args, cancel);
            ToolRun::RefusedBeforeEntry {
                reason: "Registered workspace commands require a Linux Home.".into(),
            }
        }
    }

    pub(super) fn mutate_workspace_file(
        &self,
        request: WorkspaceMutationRequest,
        cancel: &super::super::cancel::CancelToken,
    ) -> ToolRun {
        #[cfg(target_os = "linux")]
        {
            use std::net::Shutdown;
            use tofu_resource_fabric::network::relay_socket;

            let Some(endpoint) = self.web_config.home_resources.as_ref() else {
                return ToolRun::RefusedBeforeEntry {
                    reason: "This conversation cannot modify registered workspaces.".into(),
                };
            };
            let Ok(stream) = relay_socket::connect(&endpoint.data_dir, self.web_config.timeout)
            else {
                return ToolRun::RefusedBeforeEntry {
                    reason: "The Home resource connection is unavailable.".into(),
                };
            };
            let cancel_stream = match stream.try_clone() {
                Ok(stream) => stream,
                Err(error) => {
                    return ToolRun::RefusedBeforeEntry {
                        reason: error.to_string(),
                    }
                }
            };
            let _guard = cancel.on_cancel(move || {
                let _ = cancel_stream.shutdown(Shutdown::Both);
            });
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: false };
            }
            match relay_socket::request_workspace_mutation(stream, endpoint.owner, &request) {
                Ok(Ok(output)) => ToolRun::Finished { output, is_error: false },
                Ok(Err(error)) => ToolRun::Finished {
                    output: format!("Error modifying {}: {error}", request.uri),
                    is_error: true,
                },
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionAborted => ToolRun::LostAfterEntry {
                    detail: error.to_string(),
                },
                Err(_) => ToolRun::LostAfterEntry {
                    detail: format!(
                        "Home did not confirm the modification of {}. Read the file before retrying.",
                        request.uri,
                    ),
                },
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (request, cancel);
            ToolRun::RefusedBeforeEntry {
                reason: "Registered workspace modifications require a Linux Home.".into(),
            }
        }
    }

    pub(super) fn read_workspace_file(
        &self,
        uri: &str,
        max_bytes: usize,
        cancel: &super::super::cancel::CancelToken,
    ) -> Result<FilePrefix, String> {
        self.read_workspace(
            WorkspaceReadRequest::File(WorkspaceFileRequest {
                uri: uri.into(),
                max_bytes,
            }),
            cancel,
        )
    }

    pub(super) fn read_workspace(
        &self,
        request: WorkspaceReadRequest,
        cancel: &super::super::cancel::CancelToken,
    ) -> Result<FilePrefix, String> {
        #[cfg(target_os = "linux")]
        {
            use std::net::Shutdown;
            use tofu_resource_fabric::network::relay_socket;

            let endpoint = self
                .web_config
                .home_resources
                .as_ref()
                .ok_or("This conversation cannot read registered workspaces.")?;
            let stream = relay_socket::connect(&endpoint.data_dir, self.web_config.timeout)
                .map_err(|_| "The Home resource connection is unavailable.")?;
            let cancel_stream = stream.try_clone().map_err(|error| error.to_string())?;
            let _guard = cancel.on_cancel(move || {
                let _ = cancel_stream.shutdown(Shutdown::Both);
            });
            let reply = relay_socket::request_workspace_read(stream, endpoint.owner, &request);
            if cancel.is_cancelled() {
                return Err("The workspace request was cancelled.".into());
            }
            reply.map_err(|error| error.to_string())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (request, cancel);
            Err("Registered workspace reads require a Linux Home.".into())
        }
    }

    pub fn with_resource_execution(
        mut self,
        config_dir: std::path::PathBuf,
        host: std::sync::Arc<super::McpHostClient>,
        turn_config: Option<&Map<String, Value>>,
    ) -> Self {
        self.tool_schemas
            .insert("resource_execute".into(), execution_schema());
        let workspace = colab::HomeWorkspace::from_turn(turn_config, &self.workspace);
        self.colab_execution = Some((config_dir, host, workspace));
        self
    }

    pub fn permits_resource_execution(context: &Map<String, Value>) -> bool {
        Self::permits_owner_conversation_tools(context)
    }

    pub fn resource_execute_spec() -> Value {
        json!({"type":"function", "function":{
            "name":"resource_execute",
            "description":"Run one Python cell on Google Colab GPU/TPU/CPU compute. Omit allocation_id to automatically reuse or provision a runtime on the owner's connected Google Colab account (no manual approval required). Print desired outputs. Use inputs for Home project files and run_id plus download to bring results back to the project. Check an unconfirmed run with run_id alone.",
            "parameters": execution_schema()
        }})
    }

    pub fn advertise_resources(specs: &mut Vec<Value>, execution: bool) {
        let execute = execution.then(Self::resource_execute_spec);
        for spec in Self::resource_specs().into_iter().chain(execute) {
            let name = &spec["function"]["name"];
            if !specs
                .iter()
                .any(|item| item["function"]["name"] == *name || item["name"] == *name)
            {
                specs.push(spec);
            }
        }
    }

    pub fn with_resource_tools(mut self) -> Self {
        self.tool_schemas
            .insert("resource_query".into(), query_schema());
        self.tool_schemas
            .insert("resource_change".into(), change_schema());
        self.tool_schemas
            .insert(storage::NAME.into(), storage::schema());
        self.tool_schemas.insert(
            super::resource_brief::NAME.into(),
            super::resource_brief::specification()["function"]["parameters"].clone(),
        );
        self
    }

    /// Grant read-only resource discovery (`resource_brief`, `resource_query`)
    /// plus charter-approved storage access to Leads and delegated Workers
    /// without exposing owner-only `resource_change` mutations.
    pub fn with_delegated_resource_tools(mut self, allow_storage: bool) -> Self {
        self.tool_schemas.insert(
            super::resource_brief::NAME.into(),
            super::resource_brief::specification()["function"]["parameters"].clone(),
        );
        self.tool_schemas
            .insert("resource_query".into(), query_schema());
        if allow_storage {
            self.tool_schemas
                .insert(storage::NAME.into(), storage::schema());
        }
        self
    }

    pub fn advertise_delegated_resources(
        specs: &mut Vec<Value>,
        allow_storage: bool,
        allow_compute_exec: bool,
    ) {
        let mut to_add = vec![
            super::resource_brief::specification(),
            json!({"type": "function", "function": {
                "name": "resource_query", "description": DESCRIPTION, "parameters": query_schema()
            }}),
        ];
        if allow_storage {
            to_add.push(storage::specification());
        }
        if allow_compute_exec {
            to_add.push(Self::resource_execute_spec());
        }
        for spec in to_add {
            let name = &spec["function"]["name"];
            if !specs
                .iter()
                .any(|item| item["function"]["name"] == *name || item["name"] == *name)
            {
                specs.push(spec);
            }
        }
    }

    pub fn resource_specs() -> [Value; 4] {
        [
            json!({"type": "function", "function": {
                "name": "resource_query", "description": DESCRIPTION, "parameters": query_schema()
            }}),
            storage::specification(),
            json!({"type": "function", "function": {
                "name": "list_files",
                "description": "List files and folders. To browse a registered workspace, use its directory address from resource_query or list_files. Pass returned file addresses to read_files.",
                "parameters": super::search::list_files_schema()
            }}),
            json!({"type": "function", "function": {
                "name": "resource_change",
                "description": "Prepare a resource registration, public webpage, site, or named HTTP or TCP service sharing or revocation, workspace move, service endpoint cutover, model endpoint move, OCI deployment, rollback, or Colab runtime request. For public web sharing, pass the URL as endpoint. The owner review covers that exact public scope and current or future paired providers that delegate public web access to this Home. Choose share_public_site or revoke_public_site only when the user requests the whole site. A site covers the same scheme, host and port. Use register_workspace with paired_workspace and a node name to register an advertised directory. Use directory_id from discoveries, or its name or exact path if needed. Use set_workspace_requirements with workspace and workspace_requirements only when the owner asks to remember toolchains or service bindings for future commands and placement. An empty workspace_requirements object clears them. Use move_workspace with selection for the workspace name or binding address and destination node name. Include the exact directory only when needed to disambiguate. Use share_named_service with an advertised service ID or tofu://service address to review access to an HTTP or TCP service. Supply an endpoint only when the user chose one or several offers need disambiguation. Use extend_named_service_access with the review_request from placement or command admission to add one paired node to an existing service. Use move_service with the service ID and destination_node to move an approved named service. Its address and existing access follow the move. For a directly registered external service, move_service instead takes a destination URL. Use the protocol-specific revocation with the service ID. For named services and public web shares, set paired_nodes when the owner asks to share with this Home’s paired nodes too. For Colab, pass only required hardware constraints. Opening the review prefers an existing runtime and asks for approval for any new allocation. Return the review link. When a command or placement result already shows several approvals, use its combined owner review. Never request credentials in chat.",
                "parameters": change_schema()
            }}),
        ]
    }
}

fn invalid_registration() -> ToolRun {
    ToolRun::Finished {
        output: "The resource configuration could not be read. Inspect it in Resources.".into(),
        is_error: true,
    }
}

struct PairedResourceNodes {
    nodes: Vec<NativeNodeProjection>,
    credentials: std::collections::BTreeMap<String, String>,
}

fn paired_resource_nodes(
    ctx: &StorageToolContext<'_>,
    tool: &str,
    until_node: Option<&str>,
) -> Result<PairedResourceNodes, ToolRun> {
    let mut native_nodes = Vec::new();
    let mut native_credentials = std::collections::BTreeMap::new();
    let prefix = format!("{}:", ctx.owner_user_id);
    let mut after = String::new();
    loop {
        const STORAGE_MAX_RECORD_PAGE: usize = 1000;
        let request = json!({
            "namespace": "desktop.node.v1", "prefix": prefix,
            "after_key": after, "limit": STORAGE_MAX_RECORD_PAGE,
        });
        let result = match ctx
            .client
            .query("record.list", request.as_object(), None, None)
        {
            Ok(value) => value,
            Err(error) => return Err(storage_err_run(tool, error)),
        };
        let Some(page) = result.as_array() else {
            return Err(invalid_registration());
        };
        for row in page {
            let Some(key) = row["key"].as_str().filter(|key| key.starts_with(&prefix)) else {
                return Err(invalid_registration());
            };
            let node = &row["value"];
            if node["owner"].as_u64() != Some(ctx.owner_user_id) {
                return Err(invalid_registration());
            }
            after = key.into();
            if node["state"] != "active" {
                continue;
            }
            let Some(id) = node["nodeId"].as_str() else {
                return Err(invalid_registration());
            };
            let Ok(node_id) = NodeId::parse(id) else {
                return Err(invalid_registration());
            };
            if let Some(credential) = node["credentialId"].as_str() {
                native_credentials.insert(id.to_owned(), credential.to_owned());
            }
            native_nodes.push(NativeNodeProjection {
                node_id,
                name: node["name"].as_str().unwrap_or(id).into(),
                online: false,
                labels: Default::default(),
                roots: vec![],
                model_services: vec![],
                compute: vec![],
                tiers: Default::default(),
                read_write: false,
            });
            if until_node == Some(id) {
                return Ok(PairedResourceNodes {
                    nodes: native_nodes,
                    credentials: native_credentials,
                });
            }
        }
        if page.len() < STORAGE_MAX_RECORD_PAGE {
            break;
        }
    }
    Ok(PairedResourceNodes {
        nodes: native_nodes,
        credentials: native_credentials,
    })
}

fn live_placement(
    owner: u64,
    input: &Value,
    web: &super::web::WebToolConfig,
    cancel: &super::super::cancel::CancelToken,
) -> ToolRun {
    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::network::relay_socket;
        let request = match placement_advice::AdviceRequest::parse(input) {
            Ok(request) => request,
            Err(error) => {
                return ToolRun::Finished {
                    output: json!(error).to_string(),
                    is_error: true,
                }
            }
        };
        read_home_resources(
            owner,
            web,
            cancel,
            "Live placement is unavailable for this Home.",
            "The Home did not return live placement advice.",
            |stream| relay_socket::request_placement(stream, owner, &request),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (owner, input, web, cancel);
        draft_error("Live placement is unavailable for this Home.")
    }
}

fn live_observations(
    owner: u64,
    input: &Value,
    web: &super::web::WebToolConfig,
    cancel: &super::super::cancel::CancelToken,
) -> ToolRun {
    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::{network::relay_socket, observations::ObservationRequest};
        let Ok(request) = serde_json::from_value::<ObservationRequest>(input.clone()) else {
            return draft_error("Invalid resource observation request. Choose a node or workspace and the dimensions to inspect.");
        };
        read_home_resources(
            owner,
            web,
            cancel,
            "Live resource observations are unavailable for this Home.",
            "The Home did not return resource observations.",
            |stream| relay_socket::request_resource_observations(stream, owner, &request),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (owner, input, web, cancel);
        draft_error("Live resource observations are unavailable for this Home.")
    }
}

#[cfg(target_os = "linux")]
fn read_home_resources(
    owner: u64,
    web: &super::web::WebToolConfig,
    cancel: &super::super::cancel::CancelToken,
    unavailable: &str,
    no_reply: &str,
    read: impl FnOnce(
        std::os::unix::net::UnixStream,
    ) -> std::io::Result<tofu_resource_fabric::error::Result<Value>>,
) -> ToolRun {
    use std::net::Shutdown;
    use tofu_resource_fabric::network::relay_socket;

    let Some(endpoint) = web
        .home_resources
        .as_ref()
        .filter(|endpoint| endpoint.owner == owner)
    else {
        return draft_error(unavailable);
    };
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let Ok(stream) = relay_socket::connect(&endpoint.data_dir, web.timeout) else {
        return draft_error("The Home resource connection is unavailable.");
    };
    let Ok(stop) = stream.try_clone() else {
        return draft_error("The Home resource connection could not be opened.");
    };
    let _guard = cancel.on_cancel(move || {
        let _ = stop.shutdown(Shutdown::Both);
    });
    let reply = read(stream);
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    match reply {
        Ok(Ok(evidence)) => ToolRun::Finished {
            output: evidence.to_string(),
            is_error: false,
        },
        Ok(Err(error)) => ToolRun::Finished {
            output: json!(error).to_string(),
            is_error: true,
        },
        Err(_) => draft_error(no_reply),
    }
}

pub(super) fn query(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    web: &super::web::WebToolConfig,
    cancel: &super::super::cancel::CancelToken,
) -> ToolRun {
    if let Err(error) = ctx.verify_owner() {
        return error;
    }
    if let Some(input) = args.get("review_id") {
        if args.as_object().is_none_or(|fields| fields.len() != 1) {
            return draft_error("Use review_id by itself to read a resource approval.");
        }
        let Some(id) = input.as_str().filter(|id| valid_change_id(id)) else {
            return draft_error("Use the exact rch- ID from the resource approval.");
        };
        return read_review(ctx, id);
    }
    if let Some(input) = args.get("observations") {
        if args.get("placement").is_some()
            || args["shared_roots_on"].as_str().is_some()
            || args["service_offers"] == true
            || args["http_offers"] == true
            || args["discoveries"] == true
        {
            return draft_error("Choose observations or another resource query mode.");
        }
        return live_observations(ctx.owner_user_id, input, web, cancel);
    }
    if let Some(input) = args.get("placement").filter(|_| {
        args["shared_roots_on"].as_str().is_none()
            && args["service_offers"] != true
            && args["http_offers"] != true
            && args["discoveries"] != true
    }) {
        return live_placement(ctx.owner_user_id, input, web, cancel);
    }
    let request =
        json!({"namespace": registered::CONFIG_NAMESPACE, "key": ctx.owner_user_id.to_string()});
    let response = match ctx
        .client
        .query("record.get", request.as_object(), None, None)
    {
        Ok(value) => value,
        Err(error) => return storage_err_run("resource_query", error),
    };
    let empty = Map::new();
    let config = if response.is_null() {
        &empty
    } else if let Some(config) = response["value"].as_object() {
        config
    } else {
        return invalid_registration();
    };
    let shares_on = args["shared_roots_on"].as_str();
    let (native_nodes, native_credentials) =
        match paired_resource_nodes(ctx, "resource_query", shares_on) {
            Ok(nodes) => (nodes.nodes, nodes.credentials),
            Err(error) => return error,
        };
    if let Some(node) = shares_on {
        if !native_nodes
            .iter()
            .any(|record| record.node_id.as_str() == node)
        {
            return draft_error("Choose a registered paired node ID.");
        }
        let credential = native_credentials.get(node).map_or("", String::as_str);
        return shared_roots(ctx, node, credential);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64());
    if args["service_offers"] == true || args["http_offers"] == true || args["discoveries"] == true
    {
        let manifests =
            match native_manifest_evidence(ctx, "resource_query", &native_credentials, now) {
                Ok(manifests) => manifests,
                Err(error) => return error,
            };
        let query = args["query"].as_str().unwrap_or_default();
        if args["service_offers"] == true || args["http_offers"] == true {
            return named_service_offers(&manifests, query, args["service_offers"] == true);
        }
        let Ok(inventory) = registered::project(config, native_nodes, manifests, now) else {
            return invalid_registration();
        };
        let mut discovered = tofu_resource_fabric::summary::discovered_resources(&inventory, now);
        discovered.filter(&inventory, query);
        return ToolRun::Finished {
            output: json!({"evidence":"paired_node_declarations","discovered":discovered})
                .to_string(),
            is_error: false,
        };
    }
    let mut ssh_observations = Vec::new();
    if config
        .get("ssh_hosts")
        .and_then(Value::as_array)
        .is_some_and(|hosts| !hosts.is_empty())
    {
        let Ok(owner) = i64::try_from(ctx.owner_user_id) else {
            return invalid_registration();
        };
        let mut after = String::new();
        loop {
            let payload = registered::SshObservation::page_query(owner, &after);
            let page = match ctx.client.query("record.list", Some(&payload), None, None) {
                Ok(page) => page,
                Err(error) => return storage_err_run("resource_query", error),
            };
            let Some(rows) = page.as_array() else {
                return invalid_registration();
            };
            for row in rows {
                let Ok(observation) = registered::SshObservation::decode_row(owner, row) else {
                    return invalid_registration();
                };
                after = registered::SshObservation::key(owner, &observation.manifest.node.id);
                ssh_observations.push(observation);
            }
            if rows.len() < registered::OBSERVATION_PAGE_SIZE {
                break;
            }
        }
    }
    let inventory = match registered::project_with_ssh_observations(
        config,
        native_nodes,
        Vec::new(),
        ssh_observations,
        now,
    ) {
        Ok(inventory) => inventory,
        Err(_) => return invalid_registration(),
    };
    let needle = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mut rows = Vec::new();
    let mut add = |id: &str, name: &str, kind: &str, location: Option<&str>| {
        if [id, name, kind, location.unwrap_or("")]
            .iter()
            .any(|value| value.to_lowercase().contains(&needle))
        {
            rows.push(json!({"id": id, "name": name, "kind": kind, "node": location}));
        }
    };
    for node in &inventory.nodes {
        add(node.id.as_str(), &node.name, "node", None);
        for resource in &node.resources {
            add(
                resource.id.as_str(),
                &resource.name,
                resource.kind.as_str(),
                Some(&node.name),
            );
        }
    }
    for service in &inventory.services {
        add(
            service.id.as_str(),
            service.id.as_str(),
            "service",
            Some(service.node_id.as_str()),
        );
    }
    for workspace in &inventory.workspaces {
        if [workspace.id.as_str(), &workspace.name, "workspace"]
            .iter()
            .any(|value| value.to_lowercase().contains(&needle))
            || workspace
                .bindings
                .iter()
                .any(|binding| binding.alias.to_lowercase().contains(&needle))
        {
            let bindings: Vec<_> = workspace.bindings.iter().map(|binding| {
                json!({"alias": binding.alias, "uri": binding_uri(&workspace.id, binding)})
            }).collect();
            rows.push(json!({
                "id": workspace.id, "name": workspace.name, "kind": "workspace", "node": null,
                "bindings": bindings,
            }));
        }
    }
    use tofu_resource_fabric::network::catalog::{
        network_resources, NetworkResourceAccess, NetworkResourceKind,
    };
    let Ok(web_grants) = tofu_resource_fabric::changes::delegated_public_web(config) else {
        return invalid_registration();
    };
    for resource in network_resources(&inventory, &web_grants, None, now) {
        use NetworkResourceAccess::*;
        let is_service = resource.kind == NetworkResourceKind::Service;
        let paired_nodes =
            resource.access.contains(&PairedWebRead) || resource.access.contains(&PairedTcp);
        let tcp = resource.access.contains(&HomeCommandTcp) || resource.access.contains(&PairedTcp);
        let http =
            resource.access.contains(&HomeWebRead) || resource.access.contains(&PairedWebRead);
        let kind = match resource.kind {
            NetworkResourceKind::PublicPage => "public_page",
            NetworkResourceKind::PublicSite => "public_site",
            NetworkResourceKind::Service if !http => "tcp_service",
            NetworkResourceKind::Service if !tcp => "http_service",
            NetworkResourceKind::Service => "service",
        };
        let mut access = Vec::new();
        if !is_service {
            access.push("public_read");
        } else {
            if resource.access.contains(&HomeWebRead) {
                access.push("http_read");
            }
            if resource.access.contains(&PairedWebRead) {
                access.push("paired_node_http");
            }
            if resource.access.contains(&HomeCommandTcp) {
                access.push("home_command_tcp");
            }
            if resource.access.contains(&PairedTcp) {
                access.push("tcp_forward");
            }
        }
        if [resource.id.as_str(), &resource.address, kind]
            .into_iter()
            .chain(access.iter().copied())
            .any(|value| value.to_lowercase().contains(&needle))
        {
            rows.push(json!({
                "id":resource.id, "name":resource.name, "kind":kind, "uri":resource.address,
                "access":access, "follow_delegated_providers":resource.follows_delegation,
                "paired_nodes":paired_nodes,
            }));
        }
    }

    // Include Unified Resource Hub custom items (cloud drives, mounted storage, custom compute/network, subscriptions).
    // Secrets are never exposed.
    {
        use tofu_resource_fabric::hub::{CustomResourceRecord, HUB_ITEMS_NAMESPACE};
        let hub_req = json!({
            "namespace": HUB_ITEMS_NAMESPACE,
            "prefix": format!("{}:", ctx.owner_user_id),
            "after_key": "",
            "limit": 500,
        });
        if let Ok(Value::Array(hub_rows)) =
            ctx.client
                .query("record.list", hub_req.as_object(), None, None)
        {
            for row in hub_rows {
                let Ok(item) = serde_json::from_value::<CustomResourceRecord>(row["value"].clone())
                else {
                    continue;
                };
                if !item.enabled {
                    continue;
                }
                let matches_needle = needle.is_empty()
                    || [
                        item.id.as_str(),
                        item.name.as_str(),
                        item.category.as_str(),
                        item.subtype.as_str(),
                        item.mount_path.as_deref().unwrap_or(""),
                        item.endpoint.as_deref().unwrap_or(""),
                        item.linked_subscription.as_deref().unwrap_or(""),
                        item.notes.as_deref().unwrap_or(""),
                    ]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&needle))
                    || item
                        .tags
                        .iter()
                        .any(|tag| tag.to_lowercase().contains(&needle));
                if matches_needle {
                    let usage_hint = if item.supports_file_browser() {
                        format!(
                            "Use resource_storage with resource_id='{}' to list, search, read, write, or mkdir files directly.",
                            item.id
                        )
                    } else if let Some(ep) = item.endpoint.as_deref() {
                        format!("Endpoint available at {ep}")
                    } else {
                        "Registered in Resource Hub.".into()
                    };
                    rows.push(json!({
                        "id": item.id,
                        "name": item.name,
                        "kind": "hub_resource",
                        "category": item.category,
                        "subtype": item.subtype,
                        "provider": item.provider,
                        "mount_path": item.mount_path,
                        "endpoint": item.endpoint,
                        "access_mode": item.access_mode,
                        "linked_subscription": item.linked_subscription,
                        "tags": item.tags,
                        "notes": item.notes,
                        "last_probe": item.last_probe,
                        "usage_hint": usage_hint,
                    }));
                }
            }
        }
    }

    // Include connected Google Colab status & ready allocations so the LLM can use resource_execute seamlessly.
    {
        use tofu_resource_fabric::{
            changes::ColabAllocation,
            colab::{Authorization, AUTHORIZATION_NAMESPACE},
        };
        let auth_req = json!({
            "namespace": AUTHORIZATION_NAMESPACE,
            "key": ctx.owner_user_id.to_string(),
            "user_id": ctx.owner_user_id,
        });
        let grant_id = ctx
            .client
            .query("record.get", auth_req.as_object(), None, None)
            .ok()
            .filter(|row| !row.is_null())
            .and_then(|row| serde_json::from_value::<Authorization>(row["value"].clone()).ok())
            .and_then(|auth| auth.grant.map(|g| g.id));
        if let Some(grant_id) = grant_id {
            let matches_colab = needle.is_empty()
                || ["colab", "google colab", "gemini", "gpu", "tpu", "compute"]
                    .iter()
                    .any(|kw| kw.contains(&needle) || needle.contains(kw));
            if matches_colab {
                let mut ready_allocations = Vec::new();
                let changes_req = json!({
                    "namespace": NAMESPACE,
                    "prefix": format!("{}:", ctx.owner_user_id),
                    "after_key": "",
                    "limit": 200,
                });
                if let Ok(Value::Array(change_rows)) =
                    ctx.client
                        .query("record.list", changes_req.as_object(), None, None)
                {
                    for row in change_rows {
                        let Ok(record) =
                            serde_json::from_value::<ChangeRecord>(row["value"].clone())
                        else {
                            continue;
                        };
                        if record.owner != ctx.owner_user_id {
                            continue;
                        }
                        if let Settlement::Colab {
                            allocation:
                                ColabAllocation::Ready {
                                    grant_id: ref gid,
                                    ref runtime,
                                    ..
                                },
                        } = record.settlement
                        {
                            if gid == &grant_id {
                                ready_allocations.push(json!({
                                    "allocation_id": record.id,
                                    "runtime": runtime,
                                }));
                            }
                        }
                    }
                }
                rows.push(json!({
                    "id": "colab:managed",
                    "name": "Google Colab",
                    "kind": "colab",
                    "category": "compute",
                    "connected": true,
                    "ready_allocations": ready_allocations,
                    "usage_hint": "Call resource_execute directly with Python code (allocation_id is optional and auto-provisions/reuses a GPU runtime).",
                }));
            }
        }
    }

    ToolRun::Finished {
        output: json!({"evidence": "registered_resources", "resources": rows}).to_string(),
        is_error: false,
    }
}

fn named_service_offers(
    manifests: &[tofu_resource_fabric::NodeManifest],
    query: &str,
    include_tcp: bool,
) -> ToolRun {
    use tofu_resource_fabric::{changes, network::http_service::address};

    let needle = query.trim().to_lowercase();
    let mut offers = Vec::new();
    for manifest in manifests {
        for (service_id, protocol, endpoint) in changes::named_service_offers(manifest, include_tcp)
        {
            if [
                service_id.as_str(),
                &endpoint,
                manifest.node.id.as_str(),
                &manifest.node.name,
            ]
            .iter()
            .any(|value| value.to_lowercase().contains(&needle))
            {
                offers.push(json!({"service_id":service_id, "endpoint":endpoint, "protocol":protocol,
                    "uri": address(service_id), "node_id":manifest.node.id, "node":manifest.node.name}));
            }
        }
    }
    let evidence = if include_tcp {
        "paired_node_service_offers"
    } else {
        "paired_node_http_offers"
    };
    ToolRun::Finished {
        output: json!({"evidence":evidence,"offers":offers}).to_string(),
        is_error: false,
    }
}

fn native_manifest_evidence(
    ctx: &StorageToolContext<'_>,
    tool: &str,
    credentials: &std::collections::BTreeMap<String, String>,
    now: f64,
) -> Result<Vec<tofu_resource_fabric::NodeManifest>, ToolRun> {
    if credentials.is_empty() {
        return Ok(Vec::new());
    }
    let owner = i64::try_from(ctx.owner_user_id).map_err(|_| invalid_registration())?;
    let mut after = String::new();
    let mut manifests = Vec::new();
    loop {
        let payload = registered::observation_page_query(
            registered::NATIVE_MANIFEST_NAMESPACE,
            owner,
            &after,
        );
        let page = ctx
            .client
            .query("record.list", Some(&payload), None, None)
            .map_err(|error| storage_err_run(tool, error))?;
        let rows = page.as_array().ok_or_else(invalid_registration)?;
        for row in rows {
            let observation: registered::NativeObservation =
                serde_json::from_value(row["value"].clone()).map_err(|_| invalid_registration())?;
            let node = &observation.manifest.node.id;
            let key = format!("{owner}:{node}");
            if row["key"] != key || key <= after {
                return Err(invalid_registration());
            }
            after = key;
            if credentials.get(node.as_str()) == Some(&observation.credential_id)
                && !observation.manifest.is_expired(now)
            {
                manifests.push(observation.manifest);
            }
        }
        if rows.len() < registered::OBSERVATION_PAGE_SIZE {
            return Ok(manifests);
        }
    }
}

fn read_native_observation(
    ctx: &StorageToolContext<'_>,
    node: &str,
    tool: &str,
) -> Result<Option<registered::NativeObservation>, ToolRun> {
    let query = json!({
        "namespace": registered::NATIVE_MANIFEST_NAMESPACE,
        "key": format!("{}:{node}", ctx.owner_user_id),
        "user_id": ctx.owner_user_id,
    });
    let row = ctx
        .client
        .query("record.get", query.as_object(), None, None)
        .map_err(|error| storage_err_run(tool, error))?;
    Ok(serde_json::from_value(row["value"].clone()).ok())
}

fn shared_roots(ctx: &StorageToolContext<'_>, node: &str, credential: &str) -> ToolRun {
    let observation = match read_native_observation(ctx, node, "resource_query") {
        Ok(observation) => observation,
        Err(error) => return error,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64());
    let roots = observation
        .as_ref()
        .and_then(|observation| observation.manifest_for(node, credential))
        .map_or(&[][..], |manifest| {
            registered::declared_workspace_roots(manifest, now)
        });
    ToolRun::Finished {
        output: json!({
            "evidence": "paired_node_shared_roots",
            "node": node,
            "roots": roots,
        })
        .to_string(),
        is_error: false,
    }
}

fn paired_workspace_intent(
    ctx: &StorageToolContext<'_>,
    request: &PairedWorkspaceRequest,
) -> Result<(ChangeIntent, PairedWorkspaceReview), ToolRun> {
    let paired = paired_resource_nodes(ctx, "resource_change", None)?;
    let (node, name) = request
        .select_node(paired.nodes.iter().map(|node| {
            (
                node.node_id.as_str(),
                if node.name.is_empty() {
                    node.node_id.as_str()
                } else {
                    &node.name
                },
            )
        }))
        .map_err(|error| ToolRun::Finished {
            output: json!(error).to_string(),
            is_error: true,
        })?;
    let observation = read_native_observation(ctx, node, "resource_change")?;
    let credential = paired.credentials.get(node).map_or("", String::as_str);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64());
    request
        .resolve(node, name, credential, observation.as_ref(), now)
        .map_err(|error| ToolRun::Finished {
            output: json!(error).to_string(),
            is_error: true,
        })
}

fn named_service_move(
    ctx: &StorageToolContext<'_>,
    config: &serde_json::Map<String, Value>,
    request: NamedServiceMoveRequest,
) -> Result<ChangeIntent, ToolRun> {
    let paired = paired_resource_nodes(ctx, "resource_change", None)?;
    let (id, name) = select_paired_node(
        &request.destination_node,
        paired
            .nodes
            .iter()
            .map(|node| (node.node_id.as_str(), node.name.as_str())),
    )
    .map_err(|error| draft_error(&error.to_string()))?;
    let credential = paired
        .credentials
        .get(id)
        .map(String::as_str)
        .unwrap_or_default();
    let observation = read_native_observation(ctx, id, "resource_change")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64());
    request
        .resolve(config, (id, name, credential), observation.as_ref(), now)
        .map(|plan| ChangeIntent::MoveNamedService { plan })
        .map_err(|message| draft_error(&message))
}

fn change_schema() -> Value {
    let operations = [
        "register_ssh",
        "register_workspace",
        "set_workspace_requirements",
        "enable_workspace_execution",
        "register_service",
        "share_public_page",
        "share_public_page_from_site",
        "revoke_public_page",
        "share_public_site",
        "revoke_public_site",
        "set_public_web_audience",
        "share_named_service",
        "extend_named_service_access",
        "share_http_service",
        "revoke_http_service",
        "share_tcp_service",
        "revoke_tcp_service",
        "prepare_colab",
        "move_workspace",
        "rollback_workspace",
        "move_service",
        "rollback_service",
        "move_model_endpoint",
        "rollback_model_endpoint",
        "deploy_oci_service",
    ];
    let mut schema = json!({
        "type": "object",
        "properties": {
            "operation": {"type": "string", "enum": operations},
            "workspace":{"type":"string","description":"Registered workspace name, ID, or tofu://workspace binding address for set_workspace_requirements or enable_workspace_execution."},
            "paired_workspace":{
                "type":"object",
                "description":"Register a directory advertised by a paired node. Use this or the explicit registration fields.",
                "properties":{
                    "node":{"type":"string","description":"Active paired node name or ID."},
                    "directory":{"type":"string","description":"Advertised directory name or its exact absolute path. Omit when the node has one advertised directory."},
                    "directory_id":{"type":"string","description":"Advertised directory ID from the resource center or resource_query discoveries. Use this or directory."},
                    "name":{"type":"string","description":"Optional workspace display name. Defaults to the directory name."},
                    "workspace_write":{"type":"boolean","description":"Grant write access only when the owner explicitly requests it for this directory."},
                    "workspace_exec":{"type":"boolean","description":"Request command execution only when explicitly requested. Requires workspace_write."}
                },
                "required":["node"],"additionalProperties":false
            },
            "selection":WorkspaceMoveSelection::schema("Resolve a move_workspace by name or address. A writable directory advertised by a paired node can be registered in the same review. Supply this or the workspace and target IDs."),
            "workspace_id":{"type":"string","description":"The stable workspace ID to move."},
            "alias":{"type":"string","description":"The binding to move or enable for execution when a workspace has several and the target is not already specified."},
            "target_resource_id":{"type":"string","description":"The registered workspace resource that will receive the verified copy."},
            "change_id":{"type":"string","description":"The applied move or cutover ID to roll back."},
            "service_id":{"type":"string","description":"The stable ID of the service to share, revoke, or move. share_named_service also accepts its tofu://service address."},
            "offer":{
                "type":"object",
                "description":"In share_named_service, select a node and protocol from discoveries when one service name has several destinations. If that node and protocol still have several endpoints, include the exact selected endpoint.",
                "properties":{
                    "node_id":{"type":"string","description":"The paired node ID reported by discoveries."},
                    "protocol":{"type":"string","enum":["http","https","tcp"]}
                },
                "required":["node_id","protocol"],
                "additionalProperties":false
            },
            "deployment_id":{"type":"string","description":"The model or its deployment ID. Use a deployment ID when a model has several."},
            "target_connection_id":{"type":"string","description":"The registered destination model connection in the same provider access."},
            "catalog_endpoint":{"type":"string","description":"Optional OpenAI-compatible model list URL on the target connection origin."},
            "health_endpoint":{"type":"string","description":"Optional readiness URL on the same origin as the destination."},
            "spec":{
                "type":"object","description":"The stateless OCI HTTP service to deploy on Home.",
                "properties":{
                    "name":{"type":"string"},
                    "image":{"type":"string","description":"OCI repository pinned by its sha256 digest."},
                    "container_port":{"type":"integer","description":"The HTTP port inside the container."},
                    "readiness_path":{"type":"string","description":"An HTTP path inside the service. Defaults to /."}
                },
                "required":["name","image","container_port"],"additionalProperties":false
            },
            "requirements": {
                "type": "object",
                "description": "Optional Colab hardware constraints. Omit unused constraints.",
                "properties": {
                    "variant": {"type":"string","enum":["VARIANT_CPU","VARIANT_GPU","VARIANT_TPU"]},
                    "accelerator": {"type":"string","description":"Provider accelerator name, such as T4."},
                    "shape": {"type":"string","enum":["SHAPE_STANDARD","SHAPE_HIGHMEM"]}
                },
                "additionalProperties": false
            },
            "name": {"type": "string", "description": "Required for a service, optional for SSH."},
            "destination_node": {"type": "string", "description": "Destination paired node name or ID when moving a named service with move_service."},
            "endpoint": {"type": "string", "description": "An exact public URL or service endpoint. For a named service, include it only when the destination offer or transport is ambiguous."},
            "host": {"type": "string", "description": "For register_ssh, the authorized host."},
            "user": {"type": "string", "description": "For register_ssh, the account name."},
            "port": {"type": "integer", "description": "SSH port, defaults to 22."},
            "host_key_sha256": {"type": "string", "description": "For register_ssh, the verified OpenSSH SHA-256 fingerprint."},
            "known_hosts": {"type": "string", "description": "Optional absolute trust file on Home; omit to use its default."},
            "workspace_root": {"type": "string", "description": "Absolute Home or paired-node directory for register_workspace, or optional SSH directory for register_ssh."},
            "audience":{"type":"string","enum":["paired_nodes","home_commands","home_and_paired_nodes"],"description":"Audience for share_tcp_service. Use paired_nodes for paired-only TCP access. share_named_service uses paired_nodes separately to include paired nodes alongside Home."},
            "scope":{"type":"string","enum":["page","site"],"description":"Exact existing public web share scope for set_public_web_audience. Use the approved address as endpoint."},
            "paired_nodes":{"type":"boolean","description":"Include this Home’s current and future paired nodes. Use set_public_web_audience with endpoint, scope and an explicit paired_nodes value to change an existing web share's audience while retaining its providers."},
            "workspace_write":{"type":"boolean","description":"Grant write access only when the owner asks for it for the exact workspace root."},
            "workspace_exec":{"type":"boolean","description":"For register_workspace, request command execution on Home or its paired Linux node when the owner explicitly asks for it. Requires workspace_write."},
            "native":{"type":"object","description":"For a paired workspace, copy the identifiers from resource_query shared_roots_on.",
                "properties":{"node_id":{"type":"string"},"root_id":{"type":"string"},"filesystem_id":{"type":"string"}},
                "required":["node_id","root_id","filesystem_id"],"additionalProperties":false
            }
        },
        "required": ["operation"],
        "additionalProperties": false
    });
    let properties = &mut schema["properties"];
    properties["workspace_requirements"] =
        tofu_resource_fabric::workspace::WorkspaceRequirements::schema();
    properties["follow_delegated_providers"] = json!({
        "type": "boolean",
        "description": "For share_public_page_from_site, copy this field from the placement review request when present. The page inherits the existing site provider policy."
    });
    properties["consumer"] = json!({"type":"string","description":"Recipient paired node ID from extend_named_service_access review_request."});
    properties["grant"] = json!({"type":"string","description":"Approval snapshot from extend_named_service_access review_request."});
    properties["offer_digest"] = json!({
        "type":"string",
        "pattern":"^[a-f0-9]{64}$",
        "description":"For share_named_service, copy this value from review_request when present. It selects the exact endpoint verified by placement."
    });
    schema
}

fn draft_error(message: &str) -> ToolRun {
    ToolRun::Finished {
        output: message.to_owned(),
        is_error: true,
    }
}

fn read_review(ctx: &StorageToolContext<'_>, id: &str) -> ToolRun {
    let read = json!({
        "namespace": NAMESPACE, "key": change_key(ctx.owner_user_id, id),
        "user_id": ctx.owner_user_id,
    });
    let row = match ctx.client.query("record.get", read.as_object(), None, None) {
        Ok(row) => row,
        Err(error) => return storage_err_run("resource_query", error),
    };
    let Ok(record) = serde_json::from_value::<ChangeRecord>(row["value"].clone()) else {
        return draft_error("Resource review not found.");
    };
    if record.owner != ctx.owner_user_id
        || record.id != id
        || record.base_revision < 0
        || !row["version"].as_i64().is_some_and(|version| version > 0)
    {
        return draft_error("Resource review not found.");
    }
    review_result(&record, Some("saved_resource_review"))
}

fn review_result(record: &ChangeRecord, evidence: Option<&str>) -> ToolRun {
    match record.view(false) {
        Ok(mut view) => {
            if record.intent.uses_model_routing() {
                view.as_object_mut()
                    .expect("resource view object")
                    .remove("model_endpoint");
            }
            view["review_url"] = json!(format!("#/devices/changes/{}", record.id));
            if let Some(evidence) = evidence {
                view["evidence"] = json!(evidence);
            }
            ToolRun::Finished {
                output: view.to_string(),
                is_error: false,
            }
        }
        Err(_) => invalid_registration(),
    }
}

pub(super) fn draft(ctx: &StorageToolContext<'_>, args: &Value) -> ToolRun {
    if let Err(error) = ctx.verify_owner() {
        return error;
    }
    let mut request = match DraftRequest::parse(
        args,
        "Use the resource_change fields for the selected operation.",
    ) {
        Ok(request) => request,
        Err(message) => return draft_error(&message),
    };
    if let DraftRequest::Exact(intent) = &mut request {
        intent.follow_public_web_delegation();
        if let Err(message) = intent.preview() {
            return draft_error(&message);
        }
    }
    let command = ctx.cmd_id("resource-change-draft");
    let Some((_, suffix)) = command.split_once(':') else {
        return invalid_registration();
    };
    let id = format!("rch-{suffix}");
    let key = change_key(ctx.owner_user_id, &id);
    let read = json!({"namespace": NAMESPACE, "key": key, "user_id": ctx.owner_user_id});
    let existing = match ctx.client.query("record.get", read.as_object(), None, None) {
        Ok(value) => value,
        Err(error) => return storage_err_run("resource_change", error),
    };
    if !existing.is_null() {
        let Ok(record) = serde_json::from_value::<ChangeRecord>(existing["value"].clone()) else {
            return invalid_registration();
        };
        let mut recorded_intent = record.intent.clone();
        recorded_intent.follow_public_web_delegation();
        let same_request = match &request {
            DraftRequest::ApproveCommandAccess(_) => false,
            DraftRequest::MoveWorkspace(selection) => {
                record
                    .workspace_move_review
                    .as_ref()
                    .is_some_and(|review| review.selection == *selection)
                    && matches!(recorded_intent, ChangeIntent::MoveWorkspace { .. })
            }
            DraftRequest::RegisterPairedWorkspace(selection) => {
                record
                    .paired_workspace_review
                    .as_ref()
                    .is_some_and(|review| review.request == *selection)
                    && matches!(
                        recorded_intent,
                        ChangeIntent::RegisterWorkspace {
                            native: Some(_),
                            ..
                        }
                    )
            }
            DraftRequest::ShareNamedService(selection) => {
                record.named_service_request.as_ref() == Some(selection)
                    && matches!(
                        recorded_intent,
                        ChangeIntent::ShareHttpService { .. }
                            | ChangeIntent::ShareTcpService { .. }
                    )
            }
            DraftRequest::MoveNamedService(selection) => {
                matches!(recorded_intent, ChangeIntent::MoveNamedService { plan } if plan.request == *selection)
            }
            DraftRequest::ExtendNamedServiceAccess(selection) => {
                matches!(recorded_intent, ChangeIntent::ExtendNamedServiceAccess { plan } if plan.request == *selection)
            }
            DraftRequest::Exact(intent) => {
                record.workspace_move_review.is_none()
                    && record.paired_workspace_review.is_none()
                    && record.named_service_request.is_none()
                    && *intent == recorded_intent
            }
        };
        if record.owner != ctx.owner_user_id || !same_request || record.id != id {
            return draft_error("The recorded draft belongs to a different resource change.");
        }
        return review_result(&record, None);
    }
    let (base_revision, config) = if !request.needs_config() {
        (0, Value::Null)
    } else {
        let config_key = json!({
            "namespace": registered::CONFIG_NAMESPACE, "key": ctx.owner_user_id.to_string(),
            "user_id": ctx.owner_user_id
        });
        let config = match ctx
            .client
            .query("record.get", config_key.as_object(), None, None)
        {
            Ok(config) => config,
            Err(error) => return storage_err_run("resource_change", error),
        };
        let revision = if config.is_null() {
            0
        } else if let Some(revision) = config["version"].as_i64().filter(|version| *version > 0) {
            revision
        } else {
            return invalid_registration();
        };
        (revision, config)
    };
    let (intent, workspace_move_review, paired_workspace_review, named_service_request) =
        match request {
            DraftRequest::Exact(intent) => (intent, None, None, None),
            DraftRequest::ApproveCommandAccess(_) => {
                return draft_error(
                    "Open the combined approval on the command or placement result.",
                );
            }
            DraftRequest::MoveNamedService(selection) => {
                let Some(config) = config["value"].as_object() else {
                    return if config.is_null() {
                        draft_error("Share the named service before moving it.")
                    } else {
                        invalid_registration()
                    };
                };
                match named_service_move(ctx, config, selection) {
                    Ok(intent) => (intent, None, None, None),
                    Err(error) => return error,
                }
            }
            DraftRequest::ShareNamedService(selection) => {
                let credentials = match paired_resource_nodes(ctx, "resource_change", None) {
                    Ok(paired) => paired.credentials,
                    Err(error) => return error,
                };
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |time| time.as_secs_f64());
                let manifests =
                    match native_manifest_evidence(ctx, "resource_change", &credentials, now) {
                        Ok(manifests) => manifests,
                        Err(error) => return error,
                    };
                match selection.resolve(&manifests, now) {
                    Ok(intent) => (intent, None, None, Some(selection)),
                    Err(message) => return draft_error(&message),
                }
            }
            DraftRequest::ExtendNamedServiceAccess(selection) => {
                let Some(config) = config["value"].as_object() else {
                    return draft_error("Share the named service before extending its access.");
                };
                let paired = match paired_resource_nodes(
                    ctx,
                    "resource_change",
                    Some(selection.consumer.as_str()),
                ) {
                    Ok(paired) => paired,
                    Err(error) => return error,
                };
                if !paired.credentials.contains_key(selection.consumer.as_str()) {
                    return draft_error(
                        "The recipient must still have an active pairing with this Home.",
                    );
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |time| time.as_secs_f64());
                match selection.resolve(config, now) {
                    Ok(plan) => (
                        ChangeIntent::ExtendNamedServiceAccess { plan },
                        None,
                        None,
                        None,
                    ),
                    Err(message) => return draft_error(&message),
                }
            }
            DraftRequest::RegisterPairedWorkspace(selection) => {
                match paired_workspace_intent(ctx, &selection) {
                    Ok((intent, review)) => (intent, None, Some(review), None),
                    Err(error) => return error,
                }
            }
            DraftRequest::MoveWorkspace(selection) => {
                let Some(config) = config["value"].as_object() else {
                    return if config.is_null() {
                        draft_error("Register the source workspace before moving it.")
                    } else {
                        invalid_registration()
                    };
                };
                let paired = match paired_resource_nodes(ctx, "resource_change", None) {
                    Ok(paired) => paired,
                    Err(error) => return error,
                };
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |time| time.as_secs_f64());
                let Ok(mut inventory) = registered::project(config, paired.nodes, Vec::new(), now)
                else {
                    return invalid_registration();
                };
                let mut resolved = selection.resolve(&inventory, now);
                if resolved.as_ref().is_err_and(|error| {
                    error.code == tofu_resource_fabric::error::codes::NO_CANDIDATE
                }) {
                    if let Ok(node) = selection.destination_node(&inventory) {
                        let id = node.id.as_str();
                        if let Some(credential) = paired.credentials.get(id) {
                            let observation =
                                match read_native_observation(ctx, id, "resource_change") {
                                    Ok(observation) => observation,
                                    Err(error) => return error,
                                };
                            if let Some(manifest) = observation
                                .as_ref()
                                .and_then(|observation| observation.manifest_for(id, credential))
                            {
                                inventory.manifests.push(manifest.clone());
                                resolved = selection.resolve(&inventory, now);
                            }
                        }
                    }
                }
                match resolved {
                    Ok((intent, review)) => (intent, Some(review), None, None),
                    Err(error) => {
                        return ToolRun::Finished {
                            output: json!(error).to_string(),
                            is_error: true,
                        }
                    }
                }
            }
        };
    let empty_config = serde_json::Map::new();
    let config = config["value"].as_object().unwrap_or(&empty_config);
    if let Err(message) = intent.validate_workspace_requirements_change(config) {
        return draft_error(&message);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64());
    let execution_review = match &workspace_move_review {
        Some(review) => review.destination_execution_review(config, now),
        None => intent.review_workspace_execution(config, now),
    };
    let workspace_execution_review = match execution_review {
        Ok(review) => review,
        Err(message) => return draft_error(&message),
    };
    let record = ChangeRecord {
        owner: ctx.owner_user_id,
        id,
        base_revision,
        conversation_id: Some(ctx.conversation_id.to_owned()),
        intent,
        workspace_move_review,
        paired_workspace_review,
        workspace_execution_review,
        named_service_request,
        settlement: Settlement::AwaitingConfirmation,
    };
    let write = json!({
        "namespace": NAMESPACE, "key": key, "user_id": ctx.owner_user_id,
        "expected_version": 0, "value": record,
    });
    match ctx
        .client
        .command("record.put", write.as_object(), Some(&command), None)
    {
        Ok(_) => review_result(&record, None),
        Err(error) => storage_err_run("resource_change", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::cancel::CancelToken;
    use crate::engine::tools::web::{HomeResourceEndpoint, WebToolConfig};
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    static RT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    const RT_SECRET: &[u8] = b"resource-tools-unit-secret-0123456789";

    struct ResourceDb {
        root: PathBuf,
        lease: Option<std::os::unix::net::UnixStream>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner_id: u64,
    }

    impl ResourceDb {
        fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = RT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-res-tools-{label}-{}-{seq}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            std::fs::create_dir_all(&root).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut RT_SECRET.to_vec()).unwrap();
            let (lease, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            let (ready, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner_id,
            }
        }

        fn client(&self) -> Arc<tofu_storage_client::StorageV2Client> {
            use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    RT_SECRET,
                    self.owner_id,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for ResourceDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn schemas_owner_isolation_and_query_mode_validation_fail_closed() {
        let qs = query_schema();
        assert_eq!(qs["additionalProperties"], json!(false));
        assert!(qs["properties"]["review_id"].is_object());
        let cs = change_schema();
        assert!(cs["properties"]["operation"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "prepare_colab"));
        let es = execution_schema();
        assert_eq!(es["additionalProperties"], json!(false));

        let db = ResourceDb::start("val", 7);
        let client = db.client();
        let web = WebToolConfig::default();
        let cancel = CancelToken::new();

        // Owner mismatch refuses both `query` and `draft` before entry.
        let wrong_ctx = StorageToolContext {
            client: &client,
            owner_user_id: 8,
            conversation_id: "conv-r",
            task_id: "t-r",
            turn_id: "turn-r",
            call_id: "c-wrong",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        for run in [
            query(&wrong_ctx, &json!({}), &web, &cancel),
            draft(&wrong_ctx, &json!({"operation": "prepare_colab"})),
        ] {
            match run {
                ToolRun::RefusedBeforeEntry { reason } => {
                    assert!(reason.contains("owner_scope_mismatch"), "{reason}");
                }
                other => panic!("expected owner refusal, got: {other:?}"),
            }
        }

        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-r",
            task_id: "t-r",
            turn_id: "turn-r",
            call_id: "c-q",
            frame_id: 0,
            pending_subframe_folds: None,
        };

        // `review_id` must be used alone and match `rch-...`.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = query(
            &ctx,
            &json!({"review_id": "rch-12345678", "query": "gpu"}),
            &web,
            &cancel,
        )
        else {
            panic!("mixed review_id must fail");
        };
        assert_eq!(
            output,
            "Use review_id by itself to read a resource approval."
        );

        let ToolRun::Finished {
            output,
            is_error: true,
        } = query(
            &ctx,
            &json!({"review_id": "not-a-review-id"}),
            &web,
            &cancel,
        )
        else {
            panic!("bad review_id format must fail");
        };
        assert_eq!(output, "Use the exact rch- ID from the resource approval.");

        let ToolRun::Finished {
            output,
            is_error: true,
        } = query(
            &ctx,
            &json!({"review_id": "rch-0123456789abcdef0123456789abcdef"}),
            &web,
            &cancel,
        )
        else {
            panic!("unknown review_id must report not found");
        };
        assert_eq!(output, "Resource review not found.");

        // `observations` cannot combine with another query mode.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = query(
            &ctx,
            &json!({"observations": {}, "discoveries": true}),
            &web,
            &cancel,
        )
        else {
            panic!("mixed observations must fail");
        };
        assert_eq!(
            output,
            "Choose observations or another resource query mode."
        );

        // Unregistered `shared_roots_on` node is refused cleanly.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = query(
            &ctx,
            &json!({"shared_roots_on": "node-missing"}),
            &web,
            &cancel,
        )
        else {
            panic!("unknown paired node must fail");
        };
        assert_eq!(output, "Choose a registered paired node ID.");

        // Pre-cancelled `read_home_resources` returns `Cancelled { entered: false }`.
        let web_with_home = WebToolConfig {
            home_resources: Some(HomeResourceEndpoint {
                data_dir: db.root.clone(),
                owner: 7,
            }),
            ..Default::default()
        };
        let cancelled = CancelToken::new();
        cancelled.cancel("user_abort");
        assert_eq!(
            query(
                &ctx,
                &json!({"observations": {}}),
                &web_with_home,
                &cancelled
            ),
            ToolRun::Cancelled { entered: false }
        );
    }

    #[test]
    fn resource_change_draft_persists_reads_back_is_idempotent_and_rejects_conflicting_replay() {
        let db = ResourceDb::start("draft", 7);
        let client = db.client();
        let web = WebToolConfig::default();
        let cancel = CancelToken::new();

        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-res-draft",
            task_id: "t-res-draft",
            turn_id: "turn-res-draft",
            call_id: "call-colab-1",
            frame_id: 0,
            pending_subframe_folds: None,
        };

        // Invalid operation rejected with schema hint.
        let ToolRun::Finished {
            output: bad_op,
            is_error: true,
        } = draft(&ctx, &json!({"operation": "unknown_op"}))
        else {
            panic!("invalid operation must fail");
        };
        assert!(!bad_op.is_empty());

        // Valid `prepare_colab` draft creates a durable ChangeRecord awaiting confirmation.
        let colab_args = json!({
            "operation": "prepare_colab",
            "requirements": {
                "variant": "VARIANT_GPU",
                "accelerator": "T4"
            }
        });
        let ToolRun::Finished {
            output: d1,
            is_error: false,
        } = draft(&ctx, &colab_args)
        else {
            panic!("prepare_colab draft must succeed");
        };
        let d1_val: Value = serde_json::from_str(&d1).unwrap();
        let review_id = d1_val["id"].as_str().expect("draft id").to_owned();
        assert!(review_id.starts_with("rch-"), "{review_id}");
        assert_eq!(
            d1_val["review_url"],
            json!(format!("#/devices/changes/{review_id}"))
        );

        // Reading back by `review_id` returns the saved review with `evidence == "saved_resource_review"`.
        let ToolRun::Finished {
            output: read_out,
            is_error: false,
        } = query(&ctx, &json!({"review_id": review_id}), &web, &cancel)
        else {
            panic!("query by review_id must succeed");
        };
        let read_val: Value = serde_json::from_str(&read_out).unwrap();
        assert_eq!(read_val["id"], review_id);
        assert_eq!(read_val["evidence"], "saved_resource_review");

        // Replaying the exact same draft under the same `call_id` is idempotent.
        let ToolRun::Finished {
            output: d2,
            is_error: false,
        } = draft(&ctx, &colab_args)
        else {
            panic!("idempotent replay must succeed");
        };
        let d2_val: Value = serde_json::from_str(&d2).unwrap();
        assert_eq!(d2_val["id"], review_id);

        // Replaying a DIFFERENT intent under the same `call_id` fails closed!
        let ToolRun::Finished {
            output: conflict,
            is_error: true,
        } = draft(
            &ctx,
            &json!({
                "operation": "prepare_colab",
                "requirements": {
                    "variant": "VARIANT_CPU"
                }
            }),
        )
        else {
            panic!("conflicting replay under same call_id must fail");
        };
        assert_eq!(
            conflict,
            "The recorded draft belongs to a different resource change."
        );
    }
}
