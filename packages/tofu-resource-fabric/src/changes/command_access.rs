//! An owner approval for several prerequisites of one command. Items pin the
//! same canonical scopes as standalone changes and share a configuration revision.

use super::{ChangeIntent, WorkspaceExecutionReview};
use crate::network::{
    http_service,
    public_page::{PublicPage, PublicWebScope, PublicWebShare},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandAccessItem {
    pub intent: ChangeIntent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_execution_review: Option<WorkspaceExecutionReview>,
}

impl CommandAccessItem {
    fn scope(&self) -> Result<(&'static str, String), String> {
        if self.workspace_execution_review.is_some()
            != matches!(self.intent, ChangeIntent::EnableWorkspaceExecution { .. })
        {
            return Err("A command access review is missing its pinned workspace.".into());
        }
        match &self.intent {
            ChangeIntent::EnableWorkspaceExecution { .. } => Ok(("workspace", String::new())),
            ChangeIntent::SharePublicPage { endpoint, .. }
            | ChangeIntent::SharePublicPageFromSite { endpoint, .. }
            | ChangeIntent::SetPublicWebAudience {
                endpoint,
                scope: PublicWebScope::Page,
                paired_nodes: true,
            } => PublicPage::parse(endpoint)
                .map(|page| ("page", page.target().to_owned()))
                .ok_or_else(|| "Choose an exact public webpage.".into()),
            ChangeIntent::SetPublicWebAudience {
                endpoint,
                scope: PublicWebScope::Site,
                paired_nodes: true,
            } => PublicWebShare::parse(endpoint, PublicWebScope::Site)
                .map(|share| ("site", share.page().target().to_owned()))
                .ok_or_else(|| "Choose an exact public site.".into()),
            ChangeIntent::ShareHttpService { service_id, .. }
            | ChangeIntent::ShareTcpService { service_id, .. } => {
                Ok(("service", service_id.to_string()))
            }
            ChangeIntent::ExtendNamedServiceAccess { plan } => {
                let id = http_service::parse_address(&plan.request.service_id)
                    .ok_or("The named service address is invalid.")?;
                Ok(("service", id.to_string()))
            }
            _ => Err("This change is not a command access prerequisite.".into()),
        }
    }

    fn view(&self) -> Result<Value, String> {
        let mut preview = self.intent.preview()?;
        if let Some(review) = &self.workspace_execution_review {
            let workspace = review.view(&mut preview)?;
            Ok(json!({ "preview": preview, "workspace_execution_review": workspace }))
        } else {
            Ok(json!({ "preview": preview }))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandAccessReview(Vec<CommandAccessItem>);

impl CommandAccessReview {
    pub fn new(items: Vec<CommandAccessItem>) -> Result<Self, String> {
        let review = Self(items);
        review.validate()?;
        Ok(review)
    }

    fn validate(&self) -> Result<(), String> {
        if self.0.len() < 2 {
            return Err("Review at least two command access prerequisites together.".into());
        }
        let mut scopes = BTreeSet::new();
        for item in &self.0 {
            if !scopes.insert(item.scope()?) {
                return Err("Command access prerequisites must have distinct scopes.".into());
            }
        }
        Ok(())
    }

    pub fn items(&self) -> Result<&[CommandAccessItem], String> {
        self.validate()?;
        Ok(&self.0)
    }

    pub(super) fn preview(&self) -> Result<Value, String> {
        let items = self
            .items()?
            .iter()
            .map(CommandAccessItem::view)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({
            "intent": {
                "operation": "approve_command_access",
                "changes": items,
                "follow_delegated_providers": self.0.iter().any(|item| item.intent.follows_public_web_delegation()),
            }
        }))
    }

    pub(super) fn follows_public_web_delegation(&self) -> bool {
        self.0
            .iter()
            .any(|item| item.intent.follows_public_web_delegation())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::DraftRequest;

    #[test]
    fn accepts_only_distinct_command_scopes_and_rejects_resolved_input() {
        let page = |endpoint: &str| ChangeIntent::SharePublicPage {
            endpoint: endpoint.into(),
            follow_delegated_providers: true,
            paired_nodes: true,
        };
        let item = |intent| CommandAccessItem {
            intent,
            workspace_execution_review: None,
        };
        let first = page("https://example.test/first");
        let second = page("https://example.test/second");
        let valid = json!({"operation": "approve_command_access", "changes": [first, second]});
        assert!(
            matches!(DraftRequest::parse(&valid, "invalid"), Ok(DraftRequest::ApproveCommandAccess(items)) if items.len() == 2)
        );
        let review = CommandAccessReview::new(vec![item(first.clone()), item(second)]).unwrap();
        let resolved = json!(ChangeIntent::ApproveCommandAccess { review });
        assert!(DraftRequest::parse(&resolved, "invalid").is_err());
        assert!(DraftRequest::parse(&json!({"operation": "approve_command_access", "changes": [
            first, {"operation":"register_service","name":"Others","endpoint":"https://example.test"},
        ]}), "invalid").is_err());
        assert!(CommandAccessReview::new(vec![
            item(first.clone()),
            item(page("https://EXAMPLE.test:443/first")),
        ])
        .is_err());
        let edit = ChangeIntent::SetPublicWebAudience {
            endpoint: "https://EXAMPLE.test:443/first".into(),
            scope: PublicWebScope::Page,
            paired_nodes: true,
        };
        let from_site = |endpoint: &str| ChangeIntent::SharePublicPageFromSite {
            endpoint: endpoint.into(),
            follow_delegated_providers: true,
        };
        assert!(CommandAccessReview::new(vec![item(first.clone()), item(edit.clone())]).is_err());
        assert!(CommandAccessReview::new(vec![
            item(first),
            item(from_site("https://EXAMPLE.test:443/first")),
        ])
        .is_err());
        let group = json!({"operation":"approve_command_access", "changes":[
            edit, from_site("https://example.test/second"),
        ]});
        assert!(matches!(
            DraftRequest::parse(&group, "invalid"),
            Ok(DraftRequest::ApproveCommandAccess(_))
        ));
        let mut widened = group.clone();
        widened["changes"][0]["scope"] = json!("site");
        assert!(matches!(
            DraftRequest::parse(&widened, "invalid"),
            Ok(DraftRequest::ApproveCommandAccess(_))
        ));
        let site_audience = |endpoint: &str| ChangeIntent::SetPublicWebAudience {
            endpoint: endpoint.into(),
            scope: PublicWebScope::Site,
            paired_nodes: true,
        };
        assert!(CommandAccessReview::new(vec![
            item(site_audience("https://EXAMPLE.test:443/first")),
            item(site_audience("https://example.test/second")),
        ])
        .is_err());
        assert!(CommandAccessReview::new(vec![
            item(site_audience("https://example.test/")),
            item(page("https://example.test/")),
        ])
        .is_ok());
        let mut narrowed = group;
        narrowed["changes"][0]["paired_nodes"] = json!(false);
        assert!(DraftRequest::parse(&narrowed, "invalid").is_err());
    }
}
