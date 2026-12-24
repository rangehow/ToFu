//! Foreground commands on an authorized logical workspace binding. Result
//! text is a transport reply; the provider checkpoints only effect metadata.

use crate::command_services::CommandServices;
use crate::placement_advice::WorkspaceCandidates;
use crate::workspace::{
    logical_workspace_uri, ResolvedPath, WorkspaceRequirements, WorkspaceSelector,
};
use crate::workspace_mutation::{MutationReceipt, RemoteMutation};
use crate::{
    capability::{capability, WORKSPACE_EXEC},
    changes::{ChangeIntent, NamedServiceAccess, NamedServiceOffer, PublicWebReview},
    network::{http_service, public_page::PublicWebScope},
    Inventory,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::{fmt, io};

/// Legacy runners omitted empty fields. A runner that understands saved
/// requirements requests inheritance explicitly for each omitted category.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRequirementInheritance {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runtimes: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub services: bool,
}

impl WorkspaceRequirementInheritance {
    fn is_empty(&self) -> bool {
        !self.runtimes && !self.services
    }

    pub fn select(&self, saved: &WorkspaceRequirements) -> WorkspaceRequirements {
        let mut inherited = WorkspaceRequirements::default();
        if self.runtimes {
            inherited.runtimes.clone_from(&saved.runtimes);
        }
        if self.services {
            inherited.services.clone_from(&saved.services);
        }
        inherited
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<WorkspaceSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_candidates: Option<WorkspaceCandidates>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_runtime_path: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub runtimes: BTreeSet<String>,
    #[serde(
        default,
        skip_serializing_if = "WorkspaceRequirementInheritance::is_empty"
    )]
    pub inherit: WorkspaceRequirementInheritance,
    pub command: String,
    pub timeout_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home_only: bool,
    #[serde(default, skip_serializing_if = "CommandServices::is_empty")]
    pub services: CommandServices,
}

impl WorkspaceExecRequest {
    pub fn validate(&self) -> io::Result<()> {
        match (&self.selection, self.uri.is_empty(), &self.workspace_candidates) {
            (None, false, None) => {}
            (Some(selection), true, None) if !selection.workspace.trim().is_empty() => {}
            (None, true, Some(candidates)) if !matches!(candidates, WorkspaceCandidates::Explicit(list) if list.is_empty()) => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose one workspace, a workspace directory address, or a nonempty workspace candidate selection.",
                ))
            }
        }
        if self
            .home_runtime_path
            .as_deref()
            .is_some_and(|path| self.workspace_candidates.is_none() || path.contains('\0'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid Home runtime search path.",
            ));
        }
        if self.runtimes.iter().any(|name| name.trim().is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use nonempty toolchain names.",
            ));
        }
        if (self.inherit.runtimes && !self.runtimes.is_empty())
            || (self.inherit.services && !self.services.is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose explicit command requirements or the saved defaults for each category.",
            ));
        }
        validate_command(&self.command, self.timeout_seconds)?;
        self.services.validate_request()
    }
}

pub fn validate_command(command: &str, timeout_seconds: Option<f64>) -> io::Result<()> {
    if command.trim().is_empty()
        || command.contains('\0')
        || timeout_seconds.is_some_and(|seconds| {
            std::time::Duration::try_from_secs_f64(seconds)
                .ok()
                .and_then(|elapsed| std::time::Instant::now().checked_add(elapsed))
                .is_none()
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Provide a nonempty command and a valid command timeout.",
        ));
    }
    Ok(())
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecCommand {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_receipts: bool,
    pub root_id: crate::ResourceId,
    pub root_path: String,
    pub operation: RemoteMutation,
    pub command: String,
    pub timeout_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "CommandServices::is_empty")]
    pub services: CommandServices,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkspaceExecResult {
    pub receipt: MutationReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<CommandOutput>,
}

/// A writable workspace whose execution grant is missing. The Home validates
/// the live command transport before returning this recovery action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecutionApproval {
    workspace: String,
}

impl WorkspaceExecutionApproval {
    pub const CODE: &str = "workspace_execution_approval_required";

    pub fn missing_grant(inventory: &Inventory, writable: &ResolvedPath, now: f64) -> Option<Self> {
        if writable.read_only {
            return None;
        }
        let (_, resource) = inventory.resource(&writable.resource_id)?;
        let execute = capability(WORKSPACE_EXEC);
        let granted = inventory
            .granted_capabilities_for_path(resource, &writable.relative, now)
            .ok()?;
        if granted.contains(&execute)
            || !resource.declared.contains(&execute)
            || !resource.available.contains(&execute)
        {
            return None;
        }
        Some(Self {
            workspace: logical_workspace_uri(&writable.workspace_id, &writable.alias, ""),
        })
    }

    pub fn refusal(&self) -> Value {
        json!({
            "code": Self::CODE,
            "message": self.to_string(),
            "review_request": ChangeIntent::EnableWorkspaceExecution { workspace: self.workspace.clone(), alias: None },
            "next_action": "Use resource_change with review_request to prepare the owner review. Wait for approval before running the command."
        })
    }
}

impl fmt::Display for WorkspaceExecutionApproval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Commands in this workspace require workspace.exec approval.")
    }
}

impl std::error::Error for WorkspaceExecutionApproval {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedServiceChoice {
    endpoint: String,
    digest: String,
}

/// A review names the logical service and pins an exact destination through
/// its digest. Several ready destinations require an explicit owner choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceReview {
    service_id: crate::ServiceId,
    consumer: crate::NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offer_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    choices: Vec<NamedServiceChoice>,
}

impl NamedServiceReview {
    pub fn new(service_id: crate::ServiceId, consumer: crate::NodeId) -> Self {
        Self {
            service_id,
            consumer,
            grant: None,
            offer_digest: None,
            choices: Vec::new(),
        }
    }

    pub fn for_offer(
        service_id: crate::ServiceId,
        consumer: crate::NodeId,
        offer_digest: String,
    ) -> Self {
        Self {
            offer_digest: Some(offer_digest),
            ..Self::new(service_id, consumer)
        }
    }

    pub fn for_choices(
        service_id: crate::ServiceId,
        consumer: crate::NodeId,
        offers: Vec<NamedServiceOffer>,
    ) -> Self {
        Self {
            choices: offers
                .into_iter()
                .map(|offer| NamedServiceChoice {
                    endpoint: offer.endpoint().to_owned(),
                    digest: offer.digest,
                })
                .collect(),
            ..Self::new(service_id, consumer)
        }
    }

    pub fn extend_access(plan: &NamedServiceAccess) -> Self {
        Self {
            service_id: plan.service_id().clone(),
            consumer: plan.request.consumer.clone(),
            grant: Some(plan.request.grant.clone()),
            offer_digest: None,
            choices: Vec::new(),
        }
    }

    pub fn service_id(&self) -> &crate::ServiceId {
        &self.service_id
    }

    pub fn for_home(&self) -> bool {
        self.consumer.as_str() == "home" && self.grant.is_none()
    }

    pub fn advice(&self) -> Value {
        let address = http_service::address(&self.service_id);
        if let Some(grant) = &self.grant {
            return json!({
                "state": "approval_required",
                "reason": "consumer_access_missing",
                "consumer": self.consumer,
                "target": address,
                "review_request": {
                    "operation": "extend_named_service_access",
                    "service_id": address, "consumer": self.consumer, "grant": grant,
                },
                "next_action": "Use resource_change with review_request to review access for this paired node.",
            });
        }
        let mut request = json!({"operation": "share_named_service", "service_id": address});
        if let Some(offer_digest) = &self.offer_digest {
            request["offer_digest"] = json!(offer_digest);
        }
        if self.consumer.as_str() != "home" {
            request["paired_nodes"] = json!(true);
        }
        if !self.choices.is_empty() {
            let choices: Vec<_> = self
                .choices
                .iter()
                .map(|choice| {
                    let mut request = request.clone();
                    request["offer_digest"] = json!(choice.digest);
                    json!({ "endpoint": choice.endpoint, "review_request": request })
                })
                .collect();
            return json!({
                "state": "approval_required",
                "reason": "service_offer_choice_required",
                "consumer": self.consumer,
                "target": address,
                "offer_choices": choices,
                "next_action": "Ask the user to select an endpoint. Open the owner review with the selected offer's review_request.",
            });
        }
        json!({
            "state": "approval_required",
            "reason": "share_missing",
            "consumer": self.consumer,
            "target": address,
            "review_request": request,
            "next_action": "Use resource_change with review_request to open the owner review for this named service.",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandServiceReview {
    PublicWeb(PublicWebReview),
    Named(NamedServiceReview),
}

impl CommandServiceReview {
    pub fn advice(&self) -> Value {
        match self {
            Self::PublicWeb(review) => review.advice(),
            Self::Named(review) => review.advice(),
        }
    }
}

impl From<PublicWebReview> for CommandServiceReview {
    fn from(review: PublicWebReview) -> Self {
        Self::PublicWeb(review)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandServiceReviews(pub Vec<CommandServiceReview>);

impl CommandServiceReviews {
    /// Keep an existing site and its requested pages as one explicit scope
    /// choice when a paired command needs several pages from that site.
    pub fn advice(reviews: &[CommandServiceReview]) -> Vec<Value> {
        let mut sites = BTreeMap::<_, Vec<_>>::new();
        for (index, review) in reviews.iter().enumerate() {
            if let CommandServiceReview::PublicWeb(page) = review {
                if let Some(site) = page.paired_site_candidate() {
                    sites.entry(site).or_default().push((index, page));
                }
            }
        }

        let mut choices = BTreeMap::new();
        for ((consumer, site), pages) in sites {
            let distinct_pages: BTreeSet<_> =
                pages.iter().map(|(_, review)| review.target()).collect();
            if distinct_pages.len() < 2 {
                continue;
            }
            let first = pages[0].0;
            let mut seen = BTreeSet::new();
            let requests: Vec<_> = pages
                .into_iter()
                .filter_map(|(index, review)| {
                    choices.insert(index, None);
                    seen.insert(review.target()).then(|| review.intent())
                })
                .collect();
            choices.insert(first, Some(json!({
                "state": "approval_required",
                "reason": "site_access_choice_required",
                "consumer": consumer,
                "target": site,
                "review_choices": {
                    "pages": requests,
                    "site": ChangeIntent::SetPublicWebAudience {
                        endpoint: site.clone(), scope: PublicWebScope::Site, paired_nodes: true,
                    },
                },
                "next_action": "Ask the user to choose the requested pages or the entire site. Review that scope with resource_change.",
            })));
        }

        reviews
            .iter()
            .enumerate()
            .filter_map(|(index, review)| {
                choices
                    .remove(&index)
                    .unwrap_or_else(|| Some(review.advice()))
            })
            .collect()
    }

    fn message(reviews: &[CommandServiceReview]) -> &'static str {
        if !reviews.is_empty()
            && reviews
                .iter()
                .all(|review| matches!(review, CommandServiceReview::PublicWeb(_)))
        {
            "Public webpage sharing requires approval before the command can start."
        } else {
            "The command requires approval for shared resources before it can start."
        }
    }

    pub fn refusal(&self) -> Value {
        self.with_workspace_approval(None)
    }

    pub fn with_workspace_approval(&self, approval: Option<&WorkspaceExecutionApproval>) -> Value {
        let mut decision = approval
            .map(WorkspaceExecutionApproval::refusal)
            .unwrap_or_else(|| {
                json!({
                    "code": "command_service_approval_required",
                    "message": self.to_string(),
                })
            });
        if !self.0.is_empty() {
            decision["state"] = json!("approval_required");
            decision["service_reviews"] = json!(Self::advice(&self.0));
        }
        decision
    }
}

impl fmt::Display for CommandServiceReviews {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::message(&self.0))
    }
}

impl std::error::Error for CommandServiceReviews {}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceExecReply {
    Finished {
        node: crate::NodeId,
        output: CommandOutput,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    Stopped {
        entered: bool,
    },
    Refused {
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval: Option<WorkspaceExecutionApproval>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        service_reviews: Vec<CommandServiceReview>,
    },
    Unknown {
        detail: String,
    },
}

impl WorkspaceExecReply {
    pub fn refused_for_reviews(
        approval: Option<WorkspaceExecutionApproval>,
        service_reviews: Vec<CommandServiceReview>,
    ) -> Self {
        let detail = approval
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| CommandServiceReviews::message(&service_reviews).to_owned());
        Self::Refused {
            detail,
            approval,
            service_reviews,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capability::WORKSPACE_WRITE, registered, workspace::resolve_workspace_uri_for};

    #[test]
    fn approval_targets_the_binding_root_and_requires_an_available_missing_grant() {
        let config = json!({
            "home_roots":[{"resource_id":"documents","name":"Documents","path":"/srv/docs"}],
            "workspaces":[{"id":"report","name":"Report","bindings":[
                {"alias":"files","node_id":"home","resource_id":"documents","mode":"read_write"}
            ]}],
            "grants":[{"id":"write-drafts","node_id":"home","resource_id":"documents",
                "capabilities":["workspace.write"],"path_prefix":"drafts"}]
        });
        let mut inventory =
            registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
        let writable = resolve_workspace_uri_for(
            &inventory,
            "tofu://workspace/report/files/drafts/spring",
            WORKSPACE_WRITE,
            1.0,
        )
        .unwrap();
        let approval =
            WorkspaceExecutionApproval::missing_grant(&inventory, &writable, 1.0).unwrap();
        assert_eq!(
            approval.refusal()["review_request"],
            json!({
                "operation":"enable_workspace_execution","workspace":"tofu://workspace/report/files/"
            })
        );
        let mut read_only = writable.clone();
        read_only.read_only = true;
        assert!(WorkspaceExecutionApproval::missing_grant(&inventory, &read_only, 1.0).is_none());
        inventory.grants[0]
            .capabilities
            .insert(capability(WORKSPACE_EXEC));
        assert!(WorkspaceExecutionApproval::missing_grant(&inventory, &writable, 1.0).is_none());
        inventory.grants[0]
            .capabilities
            .remove(&capability(WORKSPACE_EXEC));
        inventory.nodes[0].resources[0]
            .available
            .remove(&capability(WORKSPACE_EXEC));
        assert!(WorkspaceExecutionApproval::missing_grant(&inventory, &writable, 1.0).is_none());
    }

    #[test]
    fn paired_site_choice_keeps_other_consumers_and_origins_out() {
        use crate::network::public_page::PublicPage;

        let home = crate::NodeId::parse("home").unwrap();
        let worker = crate::NodeId::parse("worker").unwrap();
        let standby = crate::NodeId::parse("standby").unwrap();
        let review = |url, consumer| {
            CommandServiceReview::PublicWeb(PublicWebReview::page_from_site(
                &PublicPage::parse(url).unwrap(),
                &home,
                consumer,
                false,
            ))
        };
        let first = review("https://web.example/first", &worker);
        let second = review("https://web.example/second", &worker);
        let other_port = review("https://web.example:8443/first", &worker);
        let other_consumer = review("https://web.example/third", &standby);
        let separate = CommandServiceReviews::advice(&[
            first.clone(),
            other_port.clone(),
            other_consumer.clone(),
        ]);
        assert_eq!(
            separate,
            vec![first.advice(), other_port.advice(), other_consumer.advice()]
        );

        let combined = CommandServiceReviews::advice(&[
            first.clone(),
            other_port.clone(),
            second.clone(),
            other_consumer.clone(),
        ]);
        assert_eq!(combined.len(), 3);
        assert_eq!(combined[0]["reason"], "site_access_choice_required");
        assert_eq!(
            combined[0]["review_choices"]["site"],
            json!({
                "operation":"set_public_web_audience", "endpoint":"https://web.example/", "scope":"site", "paired_nodes":true,
            })
        );
        assert_eq!(
            combined[0]["review_choices"]["pages"],
            json!([
                first.advice()["review_request"],
                second.advice()["review_request"],
            ])
        );
        assert_eq!(combined[1], other_port.advice());
        assert_eq!(combined[2], other_consumer.advice());
    }

    #[test]
    fn legacy_refusals_decode_without_an_approval() {
        let reply: WorkspaceExecReply =
            serde_json::from_str(r#"{"state":"refused","detail":"Denied"}"#).unwrap();
        assert!(matches!(
            reply,
            WorkspaceExecReply::Refused { approval: None, .. }
        ));
    }
}
