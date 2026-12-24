//! Type-checked resource change requests and the immutable approval record.
//! Storage, authorization and effect settlement belong to the calling ports.

use crate::{
    access::{default_connect_timeout_s, SshAccess},
    capability::{WORKSPACE_READ, WORKSPACE_SEARCH, WORKSPACE_WRITE},
    colab::{Runtime, RuntimeRequirement, RuntimeSpec},
    migration::{selection::WorkspaceMoveReview, TreeVersion, WorkspaceMove},
    model_cutover::ModelCutover,
    network::{
        http_service::{self, HttpService},
        public_page::{public_web_shares, PublicPage, PublicWebScope, PublicWebShare},
        service_exports::{
            evaluate_export_permission, BridgeKind, DataClassification, DataPolicy,
            NetworkServiceExport,
        },
        tcp_service::{self, TcpService},
    },
    oci_service::{OciService, OciServiceSpec},
    path::RootPath,
    service_cutover::{service_endpoint, ServiceCutover, ServiceTarget},
    workspace::{workspace_by_reference, DistributedWorkspace, WorkspaceRequirements},
    NodeId, ResourceId, ServiceId, WorkspaceId,
};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

mod command_access;
mod draft;
mod named_service;
mod named_service_access;
mod named_service_move;
mod paired_workspace;
mod workspace_execution;

pub use command_access::{CommandAccessItem, CommandAccessReview};
pub use draft::DraftRequest;
pub use named_service::{
    named_service_offer_digest, named_service_offers, named_service_protocols, NamedServiceOffer,
    NamedServiceOfferSelector, NamedServiceRequest,
};
pub use named_service_access::{NamedServiceAccess, NamedServiceAccessRequest};
pub use named_service_move::{NamedServiceMove, NamedServiceMoveRequest};
pub use paired_workspace::{select_paired_node, PairedWorkspaceRequest, PairedWorkspaceReview};
use workspace_execution::enable_workspace_execution;
pub use workspace_execution::WorkspaceExecutionReview;

const REGISTERED_WORKSPACE_ALIAS: &str = "files";

pub const NAMESPACE: &str = "resource_fabric.change.v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "operation", deny_unknown_fields)]
pub enum ChangeIntent {
    RegisterSsh {
        host: String,
        user: String,
        host_key_sha256: String,
        #[serde(default = "ssh_port")]
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known_hosts: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_root: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        workspace_write: bool,
    },
    PrepareColab {
        #[serde(default)]
        requirements: RuntimeRequirement,
    },
    RegisterWorkspace {
        name: String,
        workspace_root: String,
        #[serde(default, skip_serializing_if = "is_false")]
        workspace_write: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        workspace_exec: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native: Option<NativeShare>,
    },
    SetWorkspaceRequirements {
        workspace: String,
        workspace_requirements: WorkspaceRequirements,
    },
    EnableWorkspaceExecution {
        workspace: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
    },
    MoveWorkspace {
        workspace_id: WorkspaceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
        target_resource_id: ResourceId,
    },
    RollbackWorkspace {
        change_id: String,
    },
    MoveModelEndpoint {
        deployment_id: String,
        target_connection_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catalog_endpoint: Option<String>,
    },
    RollbackModelEndpoint {
        change_id: String,
    },
    MoveService {
        service_id: ServiceId,
        endpoint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        health_endpoint: Option<String>,
    },
    MoveNamedService {
        plan: NamedServiceMove,
    },
    ExtendNamedServiceAccess {
        plan: NamedServiceAccess,
    },
    ApproveCommandAccess {
        review: CommandAccessReview,
    },
    RollbackService {
        change_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        health_endpoint: Option<String>,
    },
    DeployOciService {
        spec: OciServiceSpec,
    },
    SharePublicPage {
        endpoint: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paired_nodes: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        follow_delegated_providers: bool,
    },
    SharePublicPageFromSite {
        endpoint: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        follow_delegated_providers: bool,
    },
    RevokePublicPage {
        endpoint: String,
    },
    SharePublicSite {
        endpoint: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paired_nodes: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        follow_delegated_providers: bool,
    },
    RevokePublicSite {
        endpoint: String,
    },
    SetPublicWebAudience {
        endpoint: String,
        scope: PublicWebScope,
        paired_nodes: bool,
    },
    ShareHttpService {
        service_id: ServiceId,
        endpoint: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paired_nodes: bool,
    },
    RevokeHttpService {
        service_id: ServiceId,
    },
    ShareTcpService {
        service_id: ServiceId,
        endpoint: String,
        #[serde(default)]
        audience: tcp_service::Audience,
    },
    RevokeTcpService {
        service_id: ServiceId,
    },
    RegisterService {
        name: String,
        endpoint: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeShare {
    pub node_id: NodeId,
    pub root_id: ResourceId,
    pub filesystem_id: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

const fn ssh_port() -> u16 {
    22
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRecord {
    pub owner: u64,
    pub id: String,
    pub base_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub intent: ChangeIntent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_move_review: Option<WorkspaceMoveReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_workspace_review: Option<PairedWorkspaceReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_execution_review: Option<WorkspaceExecutionReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_service_request: Option<NamedServiceRequest>,
    pub settlement: Settlement,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum Settlement {
    AwaitingConfirmation,
    Applying {
        approver: String,
        config: Map<String, Value>,
    },
    Applied {
        approver: String,
        revision: i64,
    },
    RevisionChanged {
        revision: i64,
    },
    NeedsReconciliation {
        approver: String,
    },
    Colab {
        allocation: ColabAllocation,
    },
    WorkspaceMigration {
        migration: Box<WorkspaceMigration>,
    },
    ServiceEndpoint {
        change: ServiceEndpointChange,
    },
    ModelEndpoint {
        change: ModelEndpointChange,
    },
    OciService {
        deployment: OciDeployment,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "phase", deny_unknown_fields)]
pub enum OciDeployment {
    Launching {
        approver: String,
        service: Option<OciService>,
    },
    Registering {
        approver: String,
        service: OciService,
        resource_id: String,
        config: Map<String, Value>,
    },
    Ready {
        approver: String,
        service: OciService,
        resource_id: String,
        revision: i64,
    },
    Failed {
        approver: String,
        service: Option<OciService>,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "phase", deny_unknown_fields)]
pub enum ModelEndpointChange {
    Reviewed {
        tenant: String,
        cutover: ModelCutover,
        routing_revision: i64,
    },
    Switching {
        tenant: String,
        approver: String,
        cutover: ModelCutover,
        routing_revision: i64,
        document: Value,
        updated_at: f64,
    },
    Applied {
        tenant: String,
        approver: String,
        cutover: ModelCutover,
        revision: i64,
    },
    Conflict {
        tenant: String,
        approver: String,
        cutover: ModelCutover,
    },
}

impl ModelEndpointChange {
    pub fn tenant(&self) -> &str {
        match self {
            Self::Reviewed { tenant, .. }
            | Self::Switching { tenant, .. }
            | Self::Applied { tenant, .. }
            | Self::Conflict { tenant, .. } => tenant,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "phase", deny_unknown_fields)]
pub enum ServiceEndpointChange {
    Switching {
        approver: String,
        cutover: ServiceCutover,
        config: Map<String, Value>,
    },
    Applied {
        approver: String,
        cutover: ServiceCutover,
        revision: i64,
    },
    Conflict {
        approver: String,
        cutover: ServiceCutover,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "phase", deny_unknown_fields)]
pub enum WorkspaceMigration {
    Copying {
        approver: String,
        placement: WorkspaceMove,
        version: TreeVersion,
    },
    Cutover {
        approver: String,
        placement: WorkspaceMove,
        version: TreeVersion,
        config: Map<String, Value>,
    },
    Applied {
        approver: String,
        placement: WorkspaceMove,
        version: TreeVersion,
        revision: i64,
    },
    Conflict {
        approver: String,
        placement: WorkspaceMove,
        version: TreeVersion,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "phase", deny_unknown_fields)]
pub enum ColabAllocation {
    Offered {
        grant_id: String,
        spec: RuntimeSpec,
    },
    Creating {
        grant_id: String,
        spec: RuntimeSpec,
        approver: String,
        request_id: String,
        runtime_id: String,
        operation: Option<String>,
    },
    Ready {
        grant_id: String,
        runtime: Runtime,
        outcome: ColabOutcome,
        approver: Option<String>,
    },
    Failed {
        approver: String,
        spec: RuntimeSpec,
        provider_code: i64,
        /// Local terminal reason when Google never judged the request
        /// (for example `grant_changed`): `provider_code` is then 0 and
        /// this machine-readable key explains the outcome instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Capacity wait: the owner approved this hardware, Google has no slot
    /// for it right now, and the background grabber keeps retrying creation
    /// with the same stable `request_id` until a slot opens or the owner
    /// cancels. Persisted so a restart never loses the queue position or
    /// re-asks for approval. There is deliberately no expiry: the owner
    /// cancels the wait explicitly.
    Waiting {
        grant_id: String,
        spec: RuntimeSpec,
        approver: String,
        request_id: String,
        runtime_id: String,
        operation: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColabOutcome {
    Reused,
    Created,
}

pub fn change_key(owner: u64, id: &str) -> String {
    format!("{owner}:{id}")
}

pub fn valid_change_id(id: &str) -> bool {
    id.strip_prefix("rch-").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    })
}

fn id_for(prefix: &str, identity: &str) -> String {
    let bytes = Sha256::digest(identity.as_bytes());
    let suffix: String = hex::encode(&bytes[..16]);
    format!("{prefix}-{suffix}")
}

fn validate_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(
            "Resource name must contain 1 to 128 UTF-8 bytes without control characters.".into(),
        );
    }
    Ok(name)
}

struct Registration {
    field: &'static str,
    value: Value,
    id: String,
}

impl ChangeIntent {
    pub fn uses_model_routing(&self) -> bool {
        matches!(
            self,
            Self::MoveModelEndpoint { .. } | Self::RollbackModelEndpoint { .. }
        )
    }

    fn registration(&self, default_known_hosts: &str) -> Result<Registration, String> {
        match self {
            Self::PrepareColab { .. } => {
                Err("Colab allocations use the provider authority.".into())
            }
            Self::RegisterWorkspace { .. }
            | Self::EnableWorkspaceExecution { .. }
            | Self::SetWorkspaceRequirements { .. }
            | Self::MoveWorkspace { .. }
            | Self::RollbackWorkspace { .. } => {
                Err("Workspace migration uses the workspace authority.".into())
            }
            Self::DeployOciService { .. } => {
                Err("An OCI deployment uses the container runtime authority.".into())
            }
            Self::MoveModelEndpoint { .. } | Self::RollbackModelEndpoint { .. } => {
                Err("A model endpoint cutover uses the model routing authority.".into())
            }
            Self::MoveService { .. }
            | Self::MoveNamedService { .. }
            | Self::RollbackService { .. } => {
                Err("A service cutover uses the readiness and config authority.".into())
            }
            Self::RegisterSsh {
                host,
                user,
                host_key_sha256,
                port,
                name,
                known_hosts,
                workspace_root,
                workspace_write,
            } => {
                if *workspace_write && workspace_root.is_none() {
                    return Err(
                        "Specify the exact SSH workspace root to grant write access.".into(),
                    );
                }
                let host = host.trim().to_ascii_lowercase();
                let user = user.trim();
                let name = validate_name(name.as_deref().unwrap_or(&host))?;
                let known_hosts = known_hosts.as_deref().unwrap_or(default_known_hosts);
                let access = SshAccess {
                    host: host.clone(),
                    port: *port,
                    user: user.to_owned(),
                    known_hosts: known_hosts.to_owned(),
                    identity: None,
                    host_key_sha256: host_key_sha256.trim().to_owned(),
                    connect_timeout_s: default_connect_timeout_s(),
                    proxy_jump: None,
                    control_persist_s: None,
                };
                access.validate().map_err(|error| error.message)?;
                let fingerprint = access
                    .host_key_sha256
                    .strip_prefix("SHA256:")
                    .and_then(|digest| STANDARD_NO_PAD.decode(digest).ok());
                if fingerprint.as_ref().map(Vec::len) != Some(32) {
                    return Err("A pinned SSH SHA-256 fingerprint is required.".into());
                }
                let id = id_for("ssh", &format!("{user}\0{host}\0{port}"));
                let roots = match workspace_root {
                    Some(path) => {
                        let root = RootPath::parse(path.trim()).map_err(|error| error.message)?;
                        if root.platform != crate::path::RootPlatform::Posix {
                            return Err(
                                "An SSH workspace root must be an absolute POSIX path.".into()
                            );
                        }
                        vec![json!({
                            "resource_id": format!("{id}.workspace"), "name": "workspace",
                            "path": root.path, "read_only": !workspace_write
                        })]
                    }
                    None => Vec::new(),
                };
                Ok(Registration {
                    field: "ssh_hosts",
                    value: json!({"node_id": id, "name": name, "online": false, "ssh": access, "roots": roots, "read_write": workspace_write}),
                    id,
                })
            }
            Self::SharePublicPage { .. }
            | Self::SharePublicPageFromSite { .. }
            | Self::RevokePublicPage { .. }
            | Self::SharePublicSite { .. }
            | Self::RevokePublicSite { .. }
            | Self::SetPublicWebAudience { .. }
            | Self::ShareHttpService { .. }
            | Self::RevokeHttpService { .. }
            | Self::ShareTcpService { .. }
            | Self::RevokeTcpService { .. }
            | Self::ExtendNamedServiceAccess { .. }
            | Self::ApproveCommandAccess { .. } => {
                Err("Web sharing uses the paired-node export authority.".into())
            }
            Self::RegisterService { name, endpoint } => {
                let name = validate_name(name)?;
                let url = service_endpoint(endpoint)?;
                let id = id_for("service", url.as_str());
                Ok(Registration {
                    field: "service_nodes",
                    value: json!({
                        "node_id": id, "name": name, "health": "unknown",
                        "services": [{"service_id": id, "resource_id": id, "name": name,
                            "endpoint_ref": url.as_str(), "protocol": url.scheme(), "health": "unknown"}]
                    }),
                    id,
                })
            }
        }
    }

    /// The eventual commit is reconstructed from the preview's original revision.
    /// The browser displays the returned intent so approval can cover the exact request.
    pub fn preview(&self) -> Result<Value, String> {
        if let Self::ApproveCommandAccess { review } = self {
            return review.preview();
        }
        if let Self::MoveNamedService { plan } = self {
            return Ok(plan.preview());
        }
        if let Self::ExtendNamedServiceAccess { plan } = self {
            return Ok(plan.preview());
        }
        // Only represent the default trust file here. The Home resolves its
        // actual path when preparing the authorized commit.
        if let Self::PrepareColab { requirements } = self {
            requirements.validate()?;
            return Ok(json!({"intent": self}));
        }
        if let Self::ShareTcpService {
            service_id,
            endpoint,
            ..
        } = self
        {
            let service = parse_tcp_service(service_id, endpoint)?;
            let mut intent = json!(self);
            intent["endpoint"] = json!(service.endpoint());
            return Ok(json!({"intent": intent, "address": http_service::address(service_id)}));
        }
        if let Self::RevokeTcpService { service_id } = self {
            validate_named_service_id(service_id)?;
            return Ok(json!({"intent": self, "address": http_service::address(service_id)}));
        }
        if let Self::ShareHttpService {
            service_id,
            endpoint,
            ..
        } = self
        {
            let service = parse_http_service(service_id, endpoint)?;
            let mut intent = json!(self);
            intent["endpoint"] = json!(service.endpoint());
            return Ok(json!({"intent": intent, "address": http_service::address(service_id)}));
        }
        if let Self::RevokeHttpService { service_id } = self {
            validate_named_service_id(service_id)?;
            return Ok(json!({"intent": self, "address": http_service::address(service_id)}));
        }
        let public_web = match self {
            Self::SetPublicWebAudience {
                scope, endpoint, ..
            } => Some((*scope, endpoint.as_str())),
            Self::SharePublicPageFromSite { endpoint, .. } => {
                Some((PublicWebScope::Page, endpoint.as_str()))
            }
            _ => self
                .public_web_request()
                .map(|(scope, endpoint, _)| (scope, endpoint)),
        };
        if let Some((scope, endpoint)) = public_web {
            let share = parse_public_web_share(endpoint, scope)?;
            let mut intent = json!(self);
            intent["endpoint"] = json!(share.page().target());
            if matches!(self, Self::SharePublicPageFromSite { .. }) {
                let site = parse_public_web_share(endpoint, PublicWebScope::Site)?;
                return Ok(json!({"intent": intent, "site": site.page().target()}));
            }
            return Ok(json!({"intent": intent}));
        }
        match self {
            Self::DeployOciService { spec } => {
                return Ok(
                    json!({"intent":{"operation":"deploy_oci_service","spec":spec.normalize()?}}),
                );
            }
            Self::MoveModelEndpoint {
                deployment_id,
                target_connection_id,
                catalog_endpoint,
            } => {
                for id in [deployment_id, target_connection_id] {
                    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
                        return Err(
                            "Use the registered model deployment and connection IDs.".into()
                        );
                    }
                }
                if let Some(url) = catalog_endpoint {
                    service_endpoint(url)?;
                }
                return Ok(json!({"intent": self}));
            }
            Self::RollbackModelEndpoint { change_id } if valid_change_id(change_id) => {
                return Ok(json!({"intent": self}));
            }
            Self::RollbackModelEndpoint { .. } => {
                return Err("Use the ID of an applied model endpoint cutover.".into())
            }
            Self::MoveService {
                service_id,
                endpoint,
                health_endpoint,
            } => {
                ServiceId::parse(service_id.as_str()).map_err(|error| error.message)?;
                let target = ServiceTarget::new(endpoint, health_endpoint.as_deref())?;
                return Ok(json!({"resource_id":service_id, "intent":{
                    "operation":"move_service", "service_id":service_id, "endpoint":target.endpoint,
                    "health_endpoint":target.readiness,
                }}));
            }
            Self::RollbackService {
                change_id,
                health_endpoint,
            } if valid_change_id(change_id) => {
                if let Some(health) = health_endpoint {
                    service_endpoint(health)?;
                }
                return Ok(json!({"intent": self}));
            }
            Self::RollbackService { .. } => {
                return Err("Use the ID of an applied service cutover.".into())
            }
            Self::SetWorkspaceRequirements {
                workspace_requirements,
                ..
            } => {
                workspace_requirements
                    .validate()
                    .map_err(|error| error.to_string())?;
                return Ok(json!({"intent": self}));
            }
            Self::MoveWorkspace {
                workspace_id,
                alias,
                target_resource_id,
            } => {
                WorkspaceId::parse(workspace_id.as_str()).map_err(|error| error.message)?;
                ResourceId::parse(target_resource_id.as_str()).map_err(|error| error.message)?;
                if let Some(alias) = alias {
                    crate::ids::validate_alias(alias).map_err(|error| error.message)?;
                }
                return Ok(json!({"resource_id": workspace_id, "intent": self}));
            }
            Self::RollbackWorkspace { change_id } if valid_change_id(change_id) => {
                return Ok(json!({"intent": self}));
            }
            Self::EnableWorkspaceExecution { workspace, alias } => {
                if workspace.trim().is_empty() {
                    return Err("Choose a registered workspace.".into());
                }
                if let Some(alias) = alias {
                    crate::ids::validate_alias(alias).map_err(|error| error.message)?;
                }
                return Ok(json!({"intent": self}));
            }
            Self::RegisterWorkspace {
                name,
                workspace_root,
                workspace_write,
                workspace_exec,
                native,
            } => {
                verify_workspace_exec(*workspace_exec, *workspace_write)?;
                let registration =
                    WorkspaceRegistration::new(name, workspace_root, native.as_ref())?;
                let address = format!(
                    "{}{}/{}/",
                    crate::workspace::WORKSPACE_URI_PREFIX,
                    registration.workspace,
                    REGISTERED_WORKSPACE_ALIAS,
                );
                let intent = Self::RegisterWorkspace {
                    name: registration.name,
                    workspace_root: registration.root,
                    workspace_write: *workspace_write,
                    workspace_exec: *workspace_exec,
                    native: native.clone(),
                };
                return Ok(json!({
                    "resource_id": registration.resource,
                    "workspace_id": registration.workspace,
                    "address": address,
                    "intent": intent,
                }));
            }
            Self::RollbackWorkspace { .. } => {
                return Err("Use the ID of an applied workspace move.".into())
            }
            _ => {}
        }
        let registration = self.registration("/.ssh/known_hosts")?;
        let intent = match self {
            Self::RegisterSsh { known_hosts, .. } => {
                let ssh = &registration.value["ssh"];
                let mut review = json!({
                    "operation": "register_ssh",
                    "name": registration.value["name"],
                    "host": ssh["host"], "user": ssh["user"],
                    "port": ssh["port"], "host_key_sha256": ssh["host_key_sha256"],
                });
                if known_hosts.is_some() {
                    review["known_hosts"] = ssh["known_hosts"].clone();
                }
                if let Some(root) = registration.value["roots"].get(0) {
                    review["workspace_root"] = root["path"].clone();
                    if root["read_only"] == false {
                        review["workspace_write"] = json!(true);
                    }
                }
                review
            }
            Self::PrepareColab { .. }
            | Self::RegisterWorkspace { .. }
            | Self::EnableWorkspaceExecution { .. }
            | Self::SetWorkspaceRequirements { .. }
            | Self::MoveWorkspace { .. }
            | Self::RollbackWorkspace { .. }
            | Self::MoveService { .. }
            | Self::MoveNamedService { .. }
            | Self::RollbackService { .. }
            | Self::MoveModelEndpoint { .. }
            | Self::RollbackModelEndpoint { .. }
            | Self::DeployOciService { .. }
            | Self::SharePublicPage { .. }
            | Self::SharePublicPageFromSite { .. }
            | Self::RevokePublicPage { .. }
            | Self::SharePublicSite { .. }
            | Self::RevokePublicSite { .. }
            | Self::SetPublicWebAudience { .. }
            | Self::ShareHttpService { .. }
            | Self::RevokeHttpService { .. }
            | Self::ShareTcpService { .. }
            | Self::RevokeTcpService { .. }
            | Self::ExtendNamedServiceAccess { .. }
            | Self::ApproveCommandAccess { .. } => {
                return Err("change intent was not eligible for resource registration".into());
            }
            Self::RegisterService { .. } => json!({
                "operation": "register_service", "name": registration.value["name"],
                "endpoint": registration.value["services"][0]["endpoint_ref"],
            }),
        };
        Ok(json!({"resource_id": registration.id, "intent": intent}))
    }

    pub fn validate_workspace_requirements_change(
        &self,
        config: &Map<String, Value>,
    ) -> Result<(), String> {
        if let Self::SetWorkspaceRequirements {
            workspace,
            workspace_requirements,
        } = self
        {
            workspace_requirements
                .validate()
                .map_err(|error| error.to_string())?;
            let workspaces = crate::registered::config_list(config, "workspaces")?;
            workspace_by_reference(workspace, &workspaces).map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub fn next_config(
        &self,
        mut config: Map<String, Value>,
        default_known_hosts: &str,
    ) -> Result<Map<String, Value>, String> {
        if let Self::RegisterWorkspace {
            name,
            workspace_root,
            workspace_write,
            workspace_exec,
            native,
        } = self
        {
            verify_workspace_exec(*workspace_exec, *workspace_write)?;
            return WorkspaceRegistration::new(name, workspace_root, native.as_ref())?.apply(
                config,
                *workspace_write,
                *workspace_exec,
                true,
            );
        }
        if let Self::SetWorkspaceRequirements {
            workspace,
            workspace_requirements,
        } = self
        {
            workspace_requirements
                .validate()
                .map_err(|error| error.to_string())?;
            let workspaces: Vec<DistributedWorkspace> =
                crate::registered::config_list(&config, "workspaces")?;
            let id = &workspace_by_reference(workspace, &workspaces)
                .map_err(|error| error.to_string())?
                .id;
            let registered = config
                .get_mut("workspaces")
                .and_then(Value::as_array_mut)
                .and_then(|rows| rows.iter_mut().find(|row| row["id"] == id.as_str()))
                .and_then(Value::as_object_mut)
                .ok_or("Choose a registered workspace.")?;
            if workspace_requirements.is_empty() {
                registered.remove("requirements");
            } else {
                registered.insert("requirements".into(), json!(workspace_requirements));
            }
            return Ok(config);
        }
        if let Self::RevokeTcpService { service_id } = self {
            validate_named_service_id(service_id)?;
            let exports = without_tcp_service(&config, service_id)?;
            config.insert("network_exports".into(), json!(exports));
            return Ok(config);
        }
        if let Self::RevokeHttpService { service_id } = self {
            validate_named_service_id(service_id)?;
            let exports = without_http_service(&config, service_id)?;
            config.insert("network_exports".into(), json!(exports));
            return Ok(config);
        }
        if let Some((scope, endpoint, false)) = self.public_web_request() {
            let share = parse_public_web_share(endpoint, scope)?;
            let mut exports =
                crate::registered::config_list::<NetworkServiceExport>(&config, "network_exports")?;
            exports.retain(|export| !share.matches_export(export));
            config.insert("network_exports".into(), json!(exports));
            remove_delegated_public_web(&mut config, &share)?;
            return Ok(config);
        }
        let registration = self.registration(default_known_hosts)?;
        let entries = config
            .entry(registration.field.to_owned())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or("The registered resource list is invalid.")?;
        if entries.iter().any(|entry| {
            entry["node_id"] == registration.id
                || (registration.field == "ssh_hosts"
                    && entry["ssh"]["host"]
                        .as_str()
                        .zip(registration.value["ssh"]["host"].as_str())
                        .is_some_and(|(old, new)| old.eq_ignore_ascii_case(new))
                    && entry["ssh"]["user"] == registration.value["ssh"]["user"]
                    && entry["ssh"]["port"].as_u64().unwrap_or(22)
                        == registration.value["ssh"]["port"].as_u64().unwrap_or(22))
        }) {
            return Err("This resource already has a registration.".into());
        }
        let writable = registration.value["read_write"] == true;
        let workspace_root = registration.value["roots"]
            .get(0)
            .and_then(|root| root["resource_id"].as_str())
            .map(str::to_owned);
        entries.push(registration.value);
        if let Some(resource_id) = workspace_root {
            let grants = config
                .entry("grants")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or("The resource grant list is invalid.")?;
            let mut capabilities = vec![WORKSPACE_READ, WORKSPACE_SEARCH];
            if writable {
                capabilities.push(WORKSPACE_WRITE);
            }
            let mode = if writable { "write" } else { "read" };
            grants.push(json!({
                "id": format!("{}-{mode}", registration.id),
                "node_id": registration.id,
                "resource_id": resource_id,
                "capabilities": capabilities,
            }));
        }
        Ok(config)
    }

    pub fn public_web_request(&self) -> Option<(PublicWebScope, &str, bool)> {
        match self {
            Self::SharePublicPage { endpoint, .. } => Some((PublicWebScope::Page, endpoint, true)),
            Self::RevokePublicPage { endpoint } => Some((PublicWebScope::Page, endpoint, false)),
            Self::SharePublicSite { endpoint, .. } => Some((PublicWebScope::Site, endpoint, true)),
            Self::RevokePublicSite { endpoint } => Some((PublicWebScope::Site, endpoint, false)),
            _ => None,
        }
    }

    /// Ordinary chat prepares an exact URL review for the current and later
    /// delegating providers. Existing drafts keep their saved provider scope.
    pub fn follow_public_web_delegation(&mut self) {
        match self {
            Self::SharePublicPage {
                follow_delegated_providers,
                ..
            }
            | Self::SharePublicSite {
                follow_delegated_providers,
                ..
            } => {
                *follow_delegated_providers = true;
            }
            _ => {}
        }
    }

    pub fn follows_public_web_delegation(&self) -> bool {
        if let Self::ApproveCommandAccess { review } = self {
            return review.follows_public_web_delegation();
        }
        matches!(
            self,
            Self::SharePublicPage {
                follow_delegated_providers: true,
                ..
            } | Self::SharePublicSite {
                follow_delegated_providers: true,
                ..
            } | Self::SharePublicPageFromSite {
                follow_delegated_providers: true,
                ..
            }
        )
    }

    pub fn shares_with_paired_nodes(&self) -> bool {
        matches!(
            self,
            Self::SharePublicPage {
                paired_nodes: true,
                ..
            } | Self::SharePublicSite {
                paired_nodes: true,
                ..
            }
        )
    }

    pub fn needs_default_known_hosts(&self) -> bool {
        matches!(
            self,
            Self::RegisterSsh {
                known_hosts: None,
                ..
            }
        )
    }
}

pub fn parse_public_web_share(
    endpoint: &str,
    scope: PublicWebScope,
) -> Result<PublicWebShare, String> {
    PublicWebShare::parse(endpoint.trim(), scope)
        .ok_or_else(|| "Use a public HTTP(S) URL without a query, fragment, or credentials.".into())
}

fn validate_named_service_id(id: &ServiceId) -> Result<(), String> {
    http_service::parse_address(&http_service::address(id))
        .map(|_| ())
        .ok_or_else(|| "Use a valid service ID.".into())
}

pub fn parse_http_service(id: &ServiceId, endpoint: &str) -> Result<HttpService, String> {
    HttpService::parse(id, endpoint.trim())
        .ok_or_else(|| "Provide a service ID and an exact HTTP(S) endpoint without credentials, query or fragment.".into())
}

pub fn parse_tcp_service(id: &ServiceId, endpoint: &str) -> Result<TcpService, String> {
    TcpService::parse(id, endpoint.trim())
        .ok_or_else(|| "Use a service ID and an exact tcp://host:port endpoint.".into())
}

fn without_tcp_service(
    config: &Map<String, Value>,
    id: &ServiceId,
) -> Result<Vec<NetworkServiceExport>, String> {
    let mut exports =
        crate::registered::config_list::<NetworkServiceExport>(config, "network_exports")?;
    exports
        .retain(|export| TcpService::from_export(export).is_none_or(|service| service.id() != id));
    Ok(exports)
}

pub fn share_tcp_service(
    mut config: Map<String, Value>,
    service: &TcpService,
    home: &NodeId,
    providers: impl IntoIterator<Item = NodeId>,
    audience: tcp_service::Audience,
) -> Result<Map<String, Value>, String> {
    let mut exports = without_tcp_service(&config, service.id())?;
    let providers: std::collections::BTreeSet<_> = providers.into_iter().collect();
    let scope = |id_prefix| ExportScope {
        id_prefix,
        target: service.target(),
        service_scope: tcp_service::FEATURE,
        protocol: tcp_service::PROTOCOL,
        data: DataPolicy {
            max_classification: crate::network::DataClassification::Internal,
            allow_source_egress: true,
            ..Default::default()
        },
    };
    if audience.includes_paired_nodes() {
        add_service_exports(
            &mut exports,
            home,
            providers.iter().cloned(),
            true,
            scope("page-share"),
        );
    }
    if audience.includes_home_commands() {
        add_service_exports(
            &mut exports,
            home,
            providers,
            false,
            scope("tcp-home-share"),
        );
    }
    config.insert("network_exports".into(), json!(exports));
    Ok(config)
}

fn without_http_service(
    config: &Map<String, Value>,
    id: &ServiceId,
) -> Result<Vec<NetworkServiceExport>, String> {
    let mut exports =
        crate::registered::config_list::<NetworkServiceExport>(config, "network_exports")?;
    exports
        .retain(|export| HttpService::from_export(export).is_none_or(|service| service.id() != id));
    Ok(exports)
}

pub fn share_http_service(
    mut config: Map<String, Value>,
    service: &HttpService,
    home: &NodeId,
    providers: impl IntoIterator<Item = NodeId>,
    paired_nodes: bool,
) -> Result<Map<String, Value>, String> {
    let mut exports = without_http_service(&config, service.id())?;
    add_service_exports(
        &mut exports,
        home,
        providers,
        paired_nodes,
        ExportScope {
            id_prefix: "page-share",
            target: service.target(),
            service_scope: http_service::FEATURE,
            protocol: service.protocol(),
            data: DataPolicy {
                max_classification: crate::network::DataClassification::Internal,
                ..Default::default()
            },
        },
    );
    config.insert("network_exports".into(), json!(exports));
    Ok(config)
}

/// Apply the reviewed web grant to the paired nodes checked by the Home.
pub fn share_public_web(
    config: Map<String, Value>,
    share: &PublicWebShare,
    home: &NodeId,
    providers: impl IntoIterator<Item = NodeId>,
    paired_nodes: bool,
) -> Result<Map<String, Value>, String> {
    share_public_web_with_delegation(config, share, home, providers, [], paired_nodes)
}

pub fn share_public_web_with_delegation(
    mut config: Map<String, Value>,
    share: &PublicWebShare,
    home: &NodeId,
    providers: impl IntoIterator<Item = NodeId>,
    delegated_providers: impl IntoIterator<Item = NodeId>,
    paired_nodes: bool,
) -> Result<Map<String, Value>, String> {
    remove_delegated_public_web(&mut config, share)?;
    let mut exports =
        crate::registered::config_list::<NetworkServiceExport>(&config, "network_exports")?;
    // Renewal replaces the provider set and audience, including offline nodes.
    exports.retain(|export| !share.matches_export(export));
    add_service_exports(
        &mut exports,
        home,
        providers,
        paired_nodes,
        ExportScope {
            id_prefix: "page-share",
            target: share.target(),
            service_scope: share.scope().service_scope(),
            protocol: share.page().protocol(),
            data: DataPolicy::default(),
        },
    );
    add_service_exports(
        &mut exports,
        home,
        delegated_providers,
        paired_nodes,
        ExportScope {
            id_prefix: "delegated-page-share",
            target: share.target(),
            service_scope: share.scope().delegated_service_scope(),
            protocol: share.page().protocol(),
            data: DataPolicy::default(),
        },
    );
    config.insert("network_exports".into(), json!(exports));
    Ok(config)
}

pub const DELEGATED_PUBLIC_WEB_FIELD: &str = "delegated_public_web";

/// Persist one exact approved scope independently of its serving nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedPublicWebGrant {
    pub target: String,
    pub paired_nodes: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_site: bool,
}

pub fn delegated_public_web(
    config: &Map<String, Value>,
) -> Result<Vec<DelegatedPublicWebGrant>, String> {
    let grants: Vec<DelegatedPublicWebGrant> =
        crate::registered::config_list(config, DELEGATED_PUBLIC_WEB_FIELD)?;
    let mut targets = std::collections::BTreeSet::new();
    for grant in &grants {
        if PublicWebShare::from_target(&grant.target)
            .is_none_or(|share| grant.from_site && share.scope() != PublicWebScope::Page)
            || !targets.insert(&grant.target)
        {
            return Err("Invalid or duplicate delegated public web scope.".into());
        }
    }
    Ok(grants)
}

/// Edit the audience of an existing exact share while retaining its provider
/// declarations and placement policy. Confirmation fences the config revision.
pub fn set_public_web_audience(
    mut config: Map<String, Value>,
    share: &PublicWebShare,
    home: &NodeId,
    paired_nodes: bool,
    now: f64,
) -> Result<Map<String, Value>, String> {
    let mut exports: Vec<NetworkServiceExport> =
        crate::registered::config_list(&config, "network_exports")?;
    let mut delegated = delegated_public_web(&config)?;
    let mut found = false;
    let mut changed = false;
    let home_only = [home.clone()].into();
    for export in exports.iter_mut().filter(|export| {
        share.matches_export(export)
            && export.is_standing_export(home, now)
            && export
                .data_policy
                .permits(DataClassification::Public, false)
    }) {
        if !export.allowed_consumers.is_empty() && export.allowed_consumers != home_only {
            return Err(
                "This web share has node-specific access. Review those grants individually.".into(),
            );
        }
        found = true;
        if export.allowed_consumers.is_empty() != paired_nodes {
            export.allowed_consumers = if paired_nodes {
                Default::default()
            } else {
                home_only.clone()
            };
            changed = true;
        }
    }
    if changed {
        config.insert("network_exports".into(), json!(exports));
    }
    if let Some(grant) = delegated
        .iter_mut()
        .find(|grant| grant.target == share.target())
    {
        found = true;
        if grant.paired_nodes != paired_nodes {
            grant.paired_nodes = paired_nodes;
            config.insert(DELEGATED_PUBLIC_WEB_FIELD.into(), json!(delegated));
        }
    }
    if !found {
        return Err("Approve this exact public page or site before changing its audience.".into());
    }
    Ok(config)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicWebApproval {
    Approved,
    Missing,
    HomeOnlyPage,
    HomeOnlySite { follows_delegation: bool },
    Restricted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicWebReviewReason {
    ShareMissing,
    PairedAudienceMissing,
}

/// A Home-verified missing share for one exact public page and consumer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicWebReview {
    target: String,
    protocol: String,
    consumer: NodeId,
    reason: PublicWebReviewReason,
    paired_nodes: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reuse_existing_page: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reuse_site_following_delegation: Option<bool>,
}

impl PublicWebReview {
    pub fn new(
        page: &PublicPage,
        home: &NodeId,
        consumer: &NodeId,
        reason: PublicWebReviewReason,
    ) -> Self {
        Self {
            target: page.target().into(),
            protocol: page.protocol().into(),
            consumer: consumer.clone(),
            reason,
            paired_nodes: consumer != home,
            reuse_existing_page: false,
            reuse_site_following_delegation: None,
        }
    }

    pub fn audience_for_existing_page(page: &PublicPage, home: &NodeId, consumer: &NodeId) -> Self {
        Self {
            reuse_existing_page: true,
            ..Self::new(
                page,
                home,
                consumer,
                PublicWebReviewReason::PairedAudienceMissing,
            )
        }
    }

    pub fn page_from_site(
        page: &PublicPage,
        home: &NodeId,
        consumer: &NodeId,
        follows_delegation: bool,
    ) -> Self {
        Self {
            reuse_site_following_delegation: Some(follows_delegation),
            ..Self::new(
                page,
                home,
                consumer,
                PublicWebReviewReason::PairedAudienceMissing,
            )
        }
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn for_home(&self) -> bool {
        self.consumer.as_str() == "home"
            && !self.paired_nodes
            && self.reason == PublicWebReviewReason::ShareMissing
    }

    pub(crate) fn paired_site_candidate(&self) -> Option<(&NodeId, String)> {
        if !self.paired_nodes || self.reuse_site_following_delegation.is_none() {
            return None;
        }
        let site = PublicWebShare::parse(&self.target, PublicWebScope::Site)?;
        Some((&self.consumer, site.page().target().to_owned()))
    }

    pub(crate) fn intent(&self) -> ChangeIntent {
        if self.reuse_existing_page {
            ChangeIntent::SetPublicWebAudience {
                endpoint: self.target.clone(),
                scope: PublicWebScope::Page,
                paired_nodes: true,
            }
        } else if let Some(follow_delegated_providers) = self.reuse_site_following_delegation {
            ChangeIntent::SharePublicPageFromSite {
                endpoint: self.target.clone(),
                follow_delegated_providers,
            }
        } else {
            ChangeIntent::SharePublicPage {
                endpoint: self.target.clone(),
                paired_nodes: self.paired_nodes,
                follow_delegated_providers: true,
            }
        }
    }

    pub fn advice(&self) -> Value {
        json!({
            "state": "approval_required",
            "reason": self.reason,
            "consumer": self.consumer,
            "target": self.target,
            "protocol": self.protocol,
            "review_request": self.intent(),
            "next_action": "Use resource_change with review_request to open the owner review for this public webpage.",
        })
    }
}

/// Compare the current consumer to confirmed page and site scopes. Provider
/// availability is checked separately by the live placement owner.
pub fn public_web_approval(
    config: &Map<String, Value>,
    home: &NodeId,
    consumer: &NodeId,
    page: &PublicPage,
    now: f64,
) -> Result<PublicWebApproval, String> {
    let scopes: Vec<_> = public_web_shares(page).collect();
    let mut home_only = false;
    let mut exact_page = false;
    let mut site_follows_delegation = false;
    for grant in delegated_public_web(config)? {
        if let Some(scope) = scopes.iter().find(|scope| scope.target() == grant.target) {
            if consumer == home || grant.paired_nodes {
                return Ok(PublicWebApproval::Approved);
            }
            home_only = true;
            exact_page |= scope.scope() == PublicWebScope::Page;
            site_follows_delegation |= scope.scope() == PublicWebScope::Site;
        }
    }

    let mut restricted = false;
    for export in crate::registered::config_list::<NetworkServiceExport>(config, "network_exports")?
    {
        let Some(scope) = scopes.iter().find(|scope| scope.matches_export(&export)) else {
            continue;
        };
        let permits = |node| {
            export.data_policy.allowed_environments.is_empty()
                && export
                    .data_policy
                    .permits(DataClassification::Public, false)
                && evaluate_export_permission(&export, home, node, None, None, &[], now)
                    .0
                    .effective
        };
        if permits(consumer) {
            return Ok(PublicWebApproval::Approved);
        }
        if export.allowed_consumers.len() == 1 && permits(home) {
            home_only = true;
            exact_page |= scope.scope() == PublicWebScope::Page;
        } else {
            restricted = true;
        }
    }

    Ok(if restricted {
        PublicWebApproval::Restricted
    } else if exact_page {
        PublicWebApproval::HomeOnlyPage
    } else if home_only {
        PublicWebApproval::HomeOnlySite {
            follows_delegation: site_follows_delegation,
        }
    } else {
        PublicWebApproval::Missing
    })
}

/// Derive an independent page grant from the current Home-only site providers.
/// The owner reviews only the exact page and the existing provider policy.
pub fn share_public_page_from_site(
    mut config: Map<String, Value>,
    endpoint: &str,
    home: &NodeId,
    follow_delegated_providers: bool,
    now: f64,
) -> Result<Map<String, Value>, String> {
    let page = parse_public_web_share(endpoint, PublicWebScope::Page)?;
    let site = parse_public_web_share(endpoint, PublicWebScope::Site)?;
    let mut grants = delegated_public_web(&config)?;
    let mut exports: Vec<NetworkServiceExport> =
        crate::registered::config_list(&config, "network_exports")?;
    if grants.iter().any(|grant| grant.target == page.target())
        || exports.iter().any(|export| page.matches_export(export))
    {
        return Err(
            "This page already has a share. Review its current access to make changes.".into(),
        );
    }
    let delegated_site = grants.iter().find(|grant| grant.target == site.target());
    let mut page_exports = Vec::new();
    for export in exports.iter().filter(|export| site.matches_export(export)) {
        if export.allowed_consumers.len() != 1
            || !export.allows_consumer(home)
            || !export.is_standing_export(home, now)
            || !export
                .data_policy
                .permits(DataClassification::Public, false)
        {
            return Err(
                "The site has a different access policy. Refresh the public page review.".into(),
            );
        }
        let mut derived = export.clone();
        derived.id = id_for(
            "page-from-site",
            &format!("{}\0{}", export.id, page.target()),
        );
        derived.target = page.target().into();
        derived.service_scope = crate::network::public_page::page_from_site_service_scope(
            site.delegates_export(export),
        )
        .into();
        derived.allowed_consumers.clear();
        page_exports.push(derived);
    }
    if delegated_site.is_some_and(|grant| grant.paired_nodes)
        || delegated_site.is_some() != follow_delegated_providers
        || (page_exports.is_empty() && !follow_delegated_providers)
    {
        return Err("The Home-only site share changed. Refresh the public page review.".into());
    }
    exports.extend(page_exports);
    config.insert("network_exports".into(), json!(exports));
    if follow_delegated_providers {
        grants.push(DelegatedPublicWebGrant {
            target: page.target().into(),
            paired_nodes: true,
            from_site: true,
        });
        config.insert(DELEGATED_PUBLIC_WEB_FIELD.into(), json!(grants));
    }
    Ok(config)
}

fn remove_delegated_public_web(
    config: &mut Map<String, Value>,
    share: &PublicWebShare,
) -> Result<(), String> {
    let mut grants = delegated_public_web(config)?;
    grants.retain(|grant| grant.target != share.target());
    if grants.is_empty() {
        config.remove(DELEGATED_PUBLIC_WEB_FIELD);
    } else {
        config.insert(DELEGATED_PUBLIC_WEB_FIELD.into(), json!(grants));
    }
    Ok(())
}

pub fn share_public_web_following_delegation(
    config: Map<String, Value>,
    share: &PublicWebShare,
    home: &NodeId,
    providers: impl IntoIterator<Item = NodeId>,
    paired_nodes: bool,
) -> Result<Map<String, Value>, String> {
    let mut config = share_public_web(config, share, home, providers, paired_nodes)?;
    let mut grants = delegated_public_web(&config)?;
    grants.push(DelegatedPublicWebGrant {
        target: share.target().into(),
        paired_nodes,
        from_site: false,
    });
    config.insert(DELEGATED_PUBLIC_WEB_FIELD.into(), json!(grants));
    Ok(config)
}

impl DelegatedPublicWebGrant {
    pub fn provider_scope(&self, share: &PublicWebShare) -> PublicWebScope {
        if self.from_site {
            PublicWebScope::Site
        } else {
            share.scope()
        }
    }

    pub fn project_provider(
        &self,
        share: &PublicWebShare,
        home: &NodeId,
        provider: NodeId,
        exports: &mut Vec<NetworkServiceExport>,
    ) {
        if self.target != share.target() {
            return;
        }
        add_service_exports(
            exports,
            home,
            [provider],
            self.paired_nodes,
            ExportScope {
                id_prefix: "delegated-page-share",
                target: share.target(),
                service_scope: if self.from_site {
                    crate::network::public_page::page_from_site_service_scope(true)
                } else {
                    share.scope().delegated_service_scope()
                },
                protocol: share.page().protocol(),
                data: DataPolicy::default(),
            },
        );
    }
}

struct ExportScope<'a> {
    id_prefix: &'static str,
    target: &'a str,
    service_scope: &'a str,
    protocol: &'a str,
    data: DataPolicy,
}

fn add_service_exports(
    exports: &mut Vec<NetworkServiceExport>,
    home: &NodeId,
    providers: impl IntoIterator<Item = NodeId>,
    paired_nodes: bool,
    scope: ExportScope<'_>,
) {
    for provider in providers
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
    {
        let id = id_for(scope.id_prefix, &format!("{provider}\0{}", scope.target));
        exports.push(NetworkServiceExport {
            id,
            provider_node_id: provider,
            owner_home_id: Some(home.clone()),
            bridge_kind: BridgeKind::ServiceRelay,
            target: scope.target.into(),
            service_scope: scope.service_scope.into(),
            protocol: scope.protocol.into(),
            home_allowed: true,
            node_exported: true,
            resource_allowed: true,
            // Paired callers still present their own current Home credential.
            allowed_consumers: if paired_nodes {
                Default::default()
            } else {
                [home.clone()].into()
            },
            allowed_task_scopes: Default::default(),
            max_hops: 1,
            data_policy: scope.data.clone(),
            expires_at: None,
            revoked: false,
        });
    }
}

pub(crate) fn register_workspace_move_root(
    config: Map<String, Value>,
    name: &str,
    path: &str,
    share: &NativeShare,
) -> Result<Map<String, Value>, String> {
    WorkspaceRegistration::new(name, path, Some(share))?.apply(config, true, false, false)
}

struct WorkspaceRegistration<'a> {
    root: String,
    name: String,
    resource: String,
    workspace: String,
    native: Option<&'a NativeShare>,
}

impl<'a> WorkspaceRegistration<'a> {
    fn new(name: &str, path: &str, native: Option<&'a NativeShare>) -> Result<Self, String> {
        let name = validate_name(name)?.to_owned();
        let root = RootPath::parse(path.trim()).map_err(|error| error.message)?;
        if root.platform != crate::path::RootPlatform::Posix || root.path == "/" {
            return Err("Choose an absolute POSIX project directory.".into());
        }
        let (resource, workspace) = if let Some(share) = native {
            NodeId::parse(share.node_id.as_str()).map_err(|error| error.message)?;
            ResourceId::parse(share.root_id.as_str()).map_err(|error| error.message)?;
            if share.node_id.as_str() == "home" || share.filesystem_id.is_empty() {
                return Err("Select the advertised share from a paired node.".into());
            }
            let identity = format!("{}\0{}", share.node_id, share.root_id);
            (share.root_id.to_string(), id_for("workspace", &identity))
        } else {
            (
                id_for("storage", &root.path),
                id_for("workspace", &root.path),
            )
        };
        Ok(Self {
            root: root.path,
            name,
            resource,
            workspace,
            native,
        })
    }

    fn apply(
        self,
        mut config: Map<String, Value>,
        write: bool,
        execution: bool,
        create_binding: bool,
    ) -> Result<Map<String, Value>, String> {
        if execution {
            if let Some((node, resource)) = self.existing_execution_resource(&config)? {
                return enable_workspace_execution(config, node.as_str(), resource.as_str(), None);
            }
        }
        let mut root = json!({
            "resource_id": self.resource,
            "name": self.name,
            "path": self.root,
            "read_only": !write,
        });
        let (node, grant) = if let Some(share) = self.native {
            let mut roots: Vec<crate::registered::NativeRootRegistration> =
                crate::registered::config_list(&config, "native_roots")?;
            if roots.iter().any(|existing| {
                existing.root.resource_id.as_ref() == Some(&share.root_id)
                    || (existing.node_id == share.node_id && existing.root.path == self.root)
            }) {
                return Err("This paired workspace already has a resource registration.".into());
            }
            root["filesystem_id"] = json!(share.filesystem_id);
            let root = serde_json::from_value(root)
                .map_err(|_| "Invalid paired workspace registration.")?;
            roots.push(crate::registered::NativeRootRegistration {
                node_id: share.node_id.clone(),
                root,
            });
            config.insert("native_roots".into(), json!(roots));
            (
                share.node_id.as_str(),
                id_for("workspace-grant", &self.resource),
            )
        } else {
            let mut roots: Vec<Value> = crate::registered::config_list(&config, "home_roots")?;
            if roots.iter().any(|existing| {
                existing["path"] == self.root || existing["resource_id"] == self.resource
            }) {
                return Err("This Home directory already has a resource registration.".into());
            }
            roots.push(root);
            config.insert("home_roots".into(), json!(roots));
            ("home", format!("{}-owner", self.resource))
        };
        let mut grants: Vec<Value> = crate::registered::config_list(&config, "grants")?;
        let mut capabilities = vec![WORKSPACE_READ, WORKSPACE_SEARCH];
        if write {
            capabilities.push(WORKSPACE_WRITE);
        }
        if execution {
            capabilities.push(crate::capability::WORKSPACE_EXEC);
        }
        grants.push(json!({
            "id": grant,
            "node_id": node,
            "resource_id": self.resource,
            "capabilities": capabilities,
        }));
        if create_binding {
            let mut workspaces: Vec<Value> = crate::registered::config_list(&config, "workspaces")?;
            workspaces.push(json!({
                "id": self.workspace,
                "name": self.name,
                "bindings": [{
                    "alias": REGISTERED_WORKSPACE_ALIAS,
                    "node_id": node,
                    "resource_id": self.resource,
                    "mode": if write { "read_write" } else { "read_only" },
                    "primary": true,
                }],
            }));
            config.insert("workspaces".into(), json!(workspaces));
        }
        config.insert("grants".into(), json!(grants));
        Ok(config)
    }
}

fn verify_workspace_exec(execution: bool, write: bool) -> Result<(), String> {
    if execution && !write {
        return Err("Workspace execution requires an explicitly writable root.".into());
    }
    Ok(())
}

impl ChangeRecord {
    pub fn view(&self, can_confirm: bool) -> Result<Value, String> {
        let (state, revision) = match &self.settlement {
            Settlement::AwaitingConfirmation => ("awaiting_confirmation", None),
            Settlement::Applying { .. } => ("applying", None),
            Settlement::Applied { revision, .. } => ("applied", Some(revision)),
            Settlement::RevisionChanged { revision } => ("revision_changed", Some(revision)),
            Settlement::NeedsReconciliation { .. } => ("needs_reconciliation", None),
            Settlement::WorkspaceMigration { migration } => match migration.as_ref() {
                WorkspaceMigration::Copying { .. } | WorkspaceMigration::Cutover { .. } => {
                    ("applying", None)
                }
                WorkspaceMigration::Applied { revision, .. } => ("applied", Some(revision)),
                WorkspaceMigration::Conflict { .. } => ("needs_reconciliation", None),
            },
            Settlement::OciService { deployment } => match deployment {
                OciDeployment::Launching { .. } | OciDeployment::Registering { .. } => {
                    ("applying", None)
                }
                OciDeployment::Ready { revision, .. } => ("applied", Some(revision)),
                OciDeployment::Failed { .. } => ("needs_reconciliation", None),
            },
            Settlement::ModelEndpoint { change } => match change {
                ModelEndpointChange::Reviewed { .. } => ("model_endpoint_reviewed", None),
                ModelEndpointChange::Switching { .. } => ("applying", None),
                ModelEndpointChange::Applied { revision, .. } => ("applied", Some(revision)),
                ModelEndpointChange::Conflict { .. } => ("needs_reconciliation", None),
            },
            Settlement::ServiceEndpoint { change } => match change {
                ServiceEndpointChange::Switching { .. } => ("applying", None),
                ServiceEndpointChange::Applied { revision, .. } => ("applied", Some(revision)),
                ServiceEndpointChange::Conflict { .. } => ("needs_reconciliation", None),
            },
            Settlement::Colab { allocation } => (
                match allocation {
                    ColabAllocation::Offered { .. } => "colab_offered",
                    ColabAllocation::Creating { .. } => "applying",
                    ColabAllocation::Waiting { .. } => "colab_waiting",
                    ColabAllocation::Ready { .. } => "applied",
                    ColabAllocation::Failed { .. } => "colab_failed",
                },
                None,
            ),
        };
        let mut response = json!({
            "id": self.id, "state": state, "base_revision": self.base_revision,
            "revision": revision, "conversation_id": self.conversation_id,
            "preview": self.intent.preview()?, "can_confirm": can_confirm,
        });
        if let Some(review) = &self.paired_workspace_review {
            response["preview"]["node_name"] = json!(review.node_name);
        }
        if let Some(review) = &self.workspace_execution_review {
            response["workspace_execution_review"] = review.view(&mut response["preview"])?;
        }
        if let Some(review) = &self.workspace_move_review {
            response["workspace_move_review"] = review.view();
        }
        if let Settlement::Colab { allocation } = &self.settlement {
            response["colab"] = match allocation {
                ColabAllocation::Offered { spec, .. }
                | ColabAllocation::Creating { spec, .. }
                | ColabAllocation::Waiting { spec, .. } => {
                    json!({"spec": spec})
                }
                ColabAllocation::Ready {
                    runtime, outcome, ..
                } => {
                    json!({"spec": runtime.runtime_spec, "runtime": runtime.name, "outcome": outcome})
                }
                ColabAllocation::Failed {
                    spec,
                    provider_code,
                    reason,
                    ..
                } => json!({"spec": spec, "provider_code": provider_code, "reason": reason}),
            };
        }
        if let Settlement::WorkspaceMigration { migration } = &self.settlement {
            let (placement, version, reason) = match migration.as_ref() {
                WorkspaceMigration::Copying {
                    placement, version, ..
                }
                | WorkspaceMigration::Cutover {
                    placement, version, ..
                }
                | WorkspaceMigration::Applied {
                    placement, version, ..
                } => (placement, version, None),
                WorkspaceMigration::Conflict {
                    placement,
                    version,
                    reason,
                    ..
                } => (placement, version, Some(reason)),
            };
            response["workspace_migration"] = json!({
                "workspace_id":placement.workspace,
                "alias":placement.before.alias,
                "source_resource":placement.source.resource,
                "target_resource":placement.target.resource,
                "version":version,
                "reason":reason,
            });
        }
        if let Settlement::ServiceEndpoint { change } = &self.settlement {
            let cutover = match change {
                ServiceEndpointChange::Switching { cutover, .. }
                | ServiceEndpointChange::Applied { cutover, .. }
                | ServiceEndpointChange::Conflict { cutover, .. } => cutover,
            };
            response["service_endpoint"] = json!({
                "service_id":cutover.service, "source":cutover.before.endpoint,
                "target":cutover.after.endpoint, "readiness_endpoint":cutover.after.readiness,
            });
        }
        if let Settlement::ModelEndpoint { change } = &self.settlement {
            let cutover = match change {
                ModelEndpointChange::Reviewed { cutover, .. }
                | ModelEndpointChange::Switching { cutover, .. }
                | ModelEndpointChange::Applied { cutover, .. }
                | ModelEndpointChange::Conflict { cutover, .. } => cutover,
            };
            response["model_endpoint"] = json!(cutover);
        }
        if let Settlement::OciService { deployment } = &self.settlement {
            let (service, resource_id, reason) = match deployment {
                OciDeployment::Launching { service, .. } => (service.as_ref(), None, None),
                OciDeployment::Registering {
                    service,
                    resource_id,
                    ..
                }
                | OciDeployment::Ready {
                    service,
                    resource_id,
                    ..
                } => (Some(service), Some(resource_id), None),
                OciDeployment::Failed {
                    service, reason, ..
                } => (service.as_ref(), None, Some(reason)),
            };
            response["oci_service"] = json!({
                "container_id":service.map(|service| &service.container_id),
                "endpoint":service.map(OciService::endpoint),
                "resource_id":resource_id,
                "reason":reason,
            });
        }
        Ok(response)
    }
}

#[cfg(test)]
mod public_web_review_tests {
    use super::*;

    #[test]
    fn exact_page_review_retains_the_existing_site_provider_and_expiry() {
        use crate::{
            error::codes,
            network::{public_page::PublicWebPlacement, reachability::ReachabilityState},
        };

        let mut inventory = crate::test_support::fixture_inventory();
        let home = inventory.home.node_id.clone();
        let provider = NodeId::parse("backend-server").unwrap();
        let site = parse_public_web_share("https://pages.example/", PublicWebScope::Site).unwrap();
        let page = PublicPage::parse("https://pages.example/docs").unwrap();
        let sibling = PublicPage::parse("https://pages.example/private").unwrap();
        let mut config =
            share_public_web(Map::new(), &site, &home, [provider.clone()], false).unwrap();
        config.get_mut("network_exports").unwrap()[0]["expires_at"] = json!(30.0);
        assert!(
            share_public_page_from_site(config.clone(), page.target(), &home, true, 1.0).is_err()
        );
        assert!(
            share_public_page_from_site(config.clone(), page.target(), &home, false, 31.0).is_err()
        );
        let approved =
            share_public_page_from_site(config.clone(), page.target(), &home, false, 1.0).unwrap();
        assert_eq!(approved["network_exports"][0], config["network_exports"][0]);
        assert_eq!(approved["network_exports"][1]["expires_at"], json!(30.0));
        assert_eq!(
            approved["network_exports"][1]["provider_node_id"],
            provider.as_str()
        );
        assert_eq!(
            public_web_approval(&approved, &home, &provider, &page, 1.0).unwrap(),
            PublicWebApproval::Approved
        );
        assert_eq!(
            public_web_approval(&approved, &home, &provider, &sibling, 1.0).unwrap(),
            PublicWebApproval::HomeOnlySite {
                follows_delegation: false
            }
        );
        config.get_mut("network_exports").unwrap()[0]["allowed_consumers"] =
            json!([home, "other-node"]);
        assert!(share_public_page_from_site(config, page.target(), &home, false, 1.0).is_err());

        inventory.network_exports =
            crate::registered::config_list(&approved, "network_exports").unwrap();
        let site_evidence = json!({
            "source_node_id": provider, "target": site.target(), "access_kind": "native", "protocol": "https",
            "state": "reachable", "evidence_source": "probe", "observed_at": 1.0, "ttl_seconds": 20.0,
        });
        inventory.manifests.push(serde_json::from_value(json!({
            "schema":"tofu.node-manifest/v1",
            "node":{"id":provider,"name":"Provider","kind":"server","platform":"linux","architecture":"x86_64"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":1.0,"ttl_seconds":20.0},
            "network":{
                "exported_services":[{"service_id":"docs","target":site.target(),"protocol":"https","bridge_kind":"service_relay"}],
                "reachability":[site_evidence.clone()]
            },
        })).unwrap());
        let consumer = NodeId::parse("frontend-server").unwrap();
        let place = |inventory: &crate::domain::Inventory, page: &PublicPage| {
            PublicWebPlacement::new(inventory, 2.0).unwrap().place_for(
                &consumer,
                page,
                |_, scope, delegated| scope == PublicWebScope::Site && !delegated,
                true,
            )
        };
        let (decision, scope, delegated) = place(&inventory, &page).unwrap();
        assert_eq!(scope, PublicWebScope::Site);
        assert!(!delegated);
        assert_eq!(decision.target, page.target());
        assert_eq!(
            decision.export_id.as_deref(),
            approved["network_exports"][1]["id"].as_str()
        );
        assert_eq!(decision.reachability_state, ReachabilityState::Reachable);
        assert!(place(&inventory, &sibling).is_err());

        let mut denied = site_evidence;
        denied["target"] = json!(page.target());
        denied["state"] = json!("policy_denied");
        inventory
            .network_observations
            .push(serde_json::from_value(denied).unwrap());
        assert_eq!(
            place(&inventory, &page).unwrap_err().code,
            codes::POLICY_DENIED
        );
    }

    #[test]
    fn editing_web_audience_keeps_the_exact_scope_and_original_provider_grants() {
        let home = NodeId::parse("home").unwrap();
        let fixed = NodeId::parse("offline-fixed").unwrap();
        let peer = NodeId::parse("reader").unwrap();
        let site = parse_public_web_share("https://pages.example/", PublicWebScope::Site).unwrap();
        let root = parse_public_web_share("https://pages.example/", PublicWebScope::Page).unwrap();
        let deep = PublicPage::parse("https://pages.example/docs").unwrap();
        let config =
            share_public_web_following_delegation(Map::new(), &site, &home, [fixed.clone()], false)
                .unwrap();
        let config = share_public_web(config, &root, &home, [fixed], false).unwrap();
        let expanded = set_public_web_audience(config.clone(), &site, &home, true, 1.0).unwrap();
        assert_eq!(
            public_web_approval(&expanded, &home, &peer, &deep, 1.0).unwrap(),
            PublicWebApproval::Approved
        );
        assert!(delegated_public_web(&expanded).unwrap()[0].paired_nodes);
        let mut expected = config.clone();
        expected.get_mut("network_exports").unwrap()[0]
            .as_object_mut()
            .unwrap()
            .remove("allowed_consumers");
        expected.get_mut(DELEGATED_PUBLIC_WEB_FIELD).unwrap()[0]["paired_nodes"] = true.into();
        assert_eq!(expanded, expected);
        assert_eq!(
            set_public_web_audience(expanded, &site, &home, false, 1.0).unwrap(),
            config
        );

        let mut custom = config;
        custom.get_mut("network_exports").unwrap()[0]["allowed_consumers"] = json!([home, peer]);
        assert!(set_public_web_audience(custom, &site, &home, true, 1.0)
            .unwrap_err()
            .contains("node-specific"));
        assert!(set_public_web_audience(Map::new(), &site, &home, true, 1.0).is_err());
    }

    #[test]
    fn changing_the_audience_removes_prior_provider_grants_at_that_scope() {
        let home = NodeId::parse("home").unwrap();
        let first = NodeId::parse("first-node").unwrap();
        let offline = NodeId::parse("offline-node").unwrap();
        let consumer = NodeId::parse("consumer").unwrap();
        let site = PublicWebShare::parse("https://pages.example/", PublicWebScope::Site).unwrap();
        let page =
            PublicWebShare::parse("https://pages.example/docs", PublicWebScope::Page).unwrap();
        let config = share_public_web(
            Map::new(),
            &site,
            &home,
            [first.clone(), offline.clone()],
            true,
        )
        .unwrap();
        let config = share_public_web(config, &page, &home, [offline.clone()], false).unwrap();
        let config = share_public_web(config, &site, &home, [first.clone()], false).unwrap();
        let exports: Vec<NetworkServiceExport> =
            crate::registered::config_list(&config, "network_exports").unwrap();
        let sites: Vec<_> = exports
            .iter()
            .filter(|grant| site.matches_export(grant))
            .collect();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].provider_node_id, first);
        assert!(sites[0].allows_consumer(&home));
        assert!(!sites[0].allows_consumer(&consumer));
        assert!(exports
            .iter()
            .any(|grant| page.matches_export(grant) && grant.provider_node_id == offline));
    }

    #[test]
    fn web_approval_distinguishes_missing_paired_access_and_explicit_policy() {
        let home = NodeId::parse("home").unwrap();
        let peer = NodeId::parse("peer").unwrap();
        let site = PublicWebShare::parse("https://pages.example/", PublicWebScope::Site).unwrap();
        let page = PublicPage::parse("https://pages.example/docs").unwrap();
        let other = PublicPage::parse("https://pages.example:8080/docs").unwrap();
        let config =
            share_public_web_following_delegation(Map::new(), &site, &home, [], false).unwrap();
        assert_eq!(
            public_web_approval(&config, &home, &home, &page, 1.0).unwrap(),
            PublicWebApproval::Approved
        );
        assert_eq!(
            public_web_approval(&config, &home, &peer, &page, 1.0).unwrap(),
            PublicWebApproval::HomeOnlySite {
                follows_delegation: true
            }
        );
        assert_eq!(
            public_web_approval(&config, &home, &home, &other, 1.0).unwrap(),
            PublicWebApproval::Missing
        );

        let exact = PublicWebShare::for_request(page.clone(), PublicWebScope::Page).unwrap();
        let mut exact_config =
            share_public_web(config, &exact, &home, [peer.clone()], false).unwrap();
        assert_eq!(
            public_web_approval(&exact_config, &home, &peer, &page, 1.0).unwrap(),
            PublicWebApproval::HomeOnlyPage
        );
        assert_eq!(
            PublicWebReview::audience_for_existing_page(&page, &home, &peer).advice()
                ["review_request"],
            json!({"operation":"set_public_web_audience","endpoint":page.target(), "scope":"page", "paired_nodes":true})
        );
        exact_config.get_mut("network_exports").unwrap()[0]["allowed_consumers"] =
            json!([home, "other-peer"]);
        assert_eq!(
            public_web_approval(&exact_config, &home, &peer, &page, 1.0).unwrap(),
            PublicWebApproval::Restricted
        );

        let mut config = share_public_web(Map::new(), &site, &home, [peer.clone()], true).unwrap();
        assert_eq!(
            public_web_approval(&config, &home, &peer, &page, 1.0).unwrap(),
            PublicWebApproval::Approved
        );
        config.get_mut("network_exports").unwrap()[0]["resource_allowed"] = false.into();
        assert_eq!(
            public_web_approval(&config, &home, &peer, &page, 1.0).unwrap(),
            PublicWebApproval::Restricted
        );
    }

    #[test]
    fn replace_and_revoke_keep_delegation_bound_to_the_reviewed_scope() {
        let home = NodeId::parse("home").unwrap();
        let peer = NodeId::parse("peer").unwrap();
        let site = PublicWebShare::parse("https://pages.example/", PublicWebScope::Site).unwrap();
        let page =
            PublicWebShare::parse("https://pages.example/docs", PublicWebScope::Page).unwrap();
        let prior: ChangeIntent = serde_json::from_value(json!({
            "operation":"share_public_site", "endpoint":site.page().target(), "paired_nodes":true,
        }))
        .unwrap();
        assert!(!prior.follows_public_web_delegation());

        let config =
            share_public_web_following_delegation(Map::new(), &site, &home, [], true).unwrap();
        let config =
            share_public_web_following_delegation(config, &page, &home, [], false).unwrap();
        let config =
            share_public_web_following_delegation(config, &site, &home, [], false).unwrap();
        let grants = delegated_public_web(&config).unwrap();
        assert_eq!(grants.len(), 2);
        let site_grant = grants
            .iter()
            .find(|grant| grant.target == site.target())
            .unwrap();
        let mut exports = Vec::new();
        site_grant.project_provider(&site, &home, peer.clone(), &mut exports);
        assert_eq!(exports.len(), 1);
        assert!(exports[0].allows_consumer(&home));
        assert!(!exports[0].allows_consumer(&peer));
        let revoke = ChangeIntent::RevokePublicSite {
            endpoint: site.page().target().into(),
        };
        let config = revoke.next_config(config, "").unwrap();
        assert_eq!(
            delegated_public_web(&config).unwrap()[0].target,
            page.target()
        );
    }
}
