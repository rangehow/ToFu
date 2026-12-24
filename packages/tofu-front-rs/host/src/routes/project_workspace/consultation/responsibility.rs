//! The human's standing grant and its automation rule share one publication.

use super::{admission::request_command, *};
use crate::routes::automations::{actor_subject_id, publish_responsibility_definition};
use tofu_contracts::{
    project_dispatch::{COORDINATION_BINDING_NAMESPACE, RESPONSIBILITIES_NAMESPACE},
    project_responsibility::{definition, Publication},
};
use tofu_project::dispatch_repo_ext::{resp_check_project_record, resp_validate_create};

impl Dispatch<'_> {
    async fn responsibility_envelope(&self) -> Result<Value, Error> {
        let envelope = self
            .record_envelope(RESPONSIBILITIES_NAMESPACE, &self.project)
            .await?;
        if !envelope.is_null() {
            resp_check_project_record(&envelope["value"], self.principal.owner, &self.project)
                .map_err(|_| Error::Refused(RetryRefusal::InvalidRecord))?;
            if !envelope["version"]
                .as_u64()
                .is_some_and(|version| version > 0)
            {
                return Err(Error::Refused(RetryRefusal::InvalidRecord));
            }
        }
        Ok(envelope)
    }
}

fn receipt<'a>(
    envelope: &'a Value,
    id: &str,
    command: &str,
    request: &Value,
    principal: &Value,
) -> Result<Option<&'a Value>, Error> {
    let Some(row) = envelope["value"]["responsibilities"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["view"]["responsibilityId"] == id)
        })
    else {
        return Ok(None);
    };
    if row["commandId"] != command
        || row["view"]["request"] != *request
        || row["principal"] != *principal
    {
        return Err(Error::Refused(RetryRefusal::InvalidRecord));
    }
    Ok((row["view"]["state"] != "publishing").then_some(&row["view"]))
}

pub(in crate::routes::project_workspace) async fn create(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    auth: &AuthContext,
    input: Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let scopes = [
            "automations:execute",
            "automations:manage",
            "automations:read",
            "chat",
        ];
        if !scopes.iter().all(|scope| auth.has_scope(scope)) {
            return Err(Error::Refused(RetryRefusal::Forbidden));
        }
        let dispatch = context(routes, auth, &input)?;
        let command = request_command(headers)?;
        let owner = dispatch.principal.owner;
        let tenant = dispatch.principal.tenant;
        let request = Value::Object(input);
        let id = resp_validate_create(
            &request,
            owner,
            &json!(tenant),
            &dispatch.project,
            &json!(command),
        )
        .map_err(|_| Error::InvalidInput)?;
        let subject = actor_subject_id(auth, owner);
        let principal = json!({
            "kind": "user", "owner_user_id": owner, "tenant_id": tenant,
            "subject_id": subject, "scopes": scopes,
        });
        let envelope = dispatch.responsibility_envelope().await?;
        if let Some(view) = receipt(&envelope, &id, command, &request, &principal)? {
            return Ok(v4_json_response(method, StatusCode::OK, view, request_id));
        }
        dispatch.ensure_legacy_cutover().await?;
        let binding = dispatch
            .record_envelope(COORDINATION_BINDING_NAMESPACE, &dispatch.project)
            .await?;
        let binding_revision = binding["version"]
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or(Error::Refused(RetryRefusal::BindingChanged))?;
        let publication = Publication {
            project_path: dispatch.project.clone(),
            expected_version: envelope["version"].as_u64().unwrap_or(0),
            binding_revision,
            command_id: command.to_owned(),
            principal,
            request,
        };
        let row = publication
            .row(
                owner as u64,
                tenant.unwrap_or_default(),
                &subject,
                now_millis() as u64,
                |bytes| format!("{:x}", Sha256::digest(bytes)),
            )
            .ok_or(Error::InvalidInput)?;
        if row["view"]["responsibilityId"] != id {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        if !publication.binding_matches(&binding, owner as u64) {
            return Err(Error::Refused(RetryRefusal::BindingChanged));
        }
        let compiled = definition(&row["view"], &dispatch.project);
        let response = publish_responsibility_definition(
            routes,
            method,
            path,
            auth,
            &compiled,
            &publication,
            request_id,
        )
        .await
        .ok_or(Error::InvalidInput)?;
        if response.status().is_client_error() && response.status() != StatusCode::CONFLICT {
            return Ok(response);
        }
        let envelope = dispatch.responsibility_envelope().await?;
        match receipt(
            &envelope,
            &id,
            command,
            &publication.request,
            &publication.principal,
        )? {
            Some(view) => Ok(v4_json_response(method, StatusCode::OK, view, request_id)),
            None if !response.status().is_success() => Ok(response),
            None => Err(Error::Refused(RetryRefusal::InvalidRecord)),
        }
    }
    .await;
    result.unwrap_or_else(|error| error.problem(method, path, request_id))
}
