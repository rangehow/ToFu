//! Only fixed Google origins and the Colab service can receive the user's bearer.
use super::{oauth::valid_project, Body, Request};
use serde_json::{json, Value};
use url::Url;

const SERVICE: &str = "colaboratory.googleapis.com";
const USAGE: &str = "https://serviceusage.googleapis.com/v1";
pub fn enable_api(project: &str) -> Option<Request> {
    if !valid_project(project) {
        return None;
    }
    Some(Request {
        url: Url::parse(&format!(
            "{USAGE}/projects/{project}/services/{SERVICE}:enable"
        ))
        .ok()?,
        body: Body::Json(json!({})),
    })
}
pub fn service_operation(name: &str) -> Option<Request> {
    let id = name.strip_prefix("operations/")?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    Some(Request {
        url: Url::parse(&format!("{USAGE}/{name}")).ok()?,
        body: Body::Empty,
    })
}
pub fn api_link(project: Option<&str>) -> String {
    let mut url = Url::parse(&format!(
        "https://console.cloud.google.com/apis/library/{SERVICE}"
    ))
    .expect("Google Cloud Console");
    if let Some(project) = project {
        url.query_pairs_mut().append_pair("project", project);
    }
    url.into()
}

pub fn api_disabled(body: &Value) -> bool {
    let error = &body["error"];
    let disabled = |value: &Value| {
        matches!(
            value["reason"].as_str(),
            Some("SERVICE_DISABLED" | "accessNotConfigured")
        ) && value["metadata"]["service"]
            .as_str()
            .is_none_or(|service| service == SERVICE)
    };
    disabled(error)
        || ["details", "errors"].iter().any(|key| {
            error[key]
                .as_array()
                .is_some_and(|entries| entries.iter().any(disabled))
        })
        || error["status"] == "SERVICE_DISABLED"
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colab_only_service_usage() {
        assert!(enable_api("../other").is_none());
        for name in [
            "operations/..",
            "operations/x?t",
            "https://example.org/",
            "operations//evil",
        ] {
            assert!(service_operation(name).is_none());
        }
        assert!(!api_disabled(
            &json!({"error":{"details":[{"reason":"SERVICE_DISABLED","metadata":{"service":"other.googleapis.com"}}]}})
        ));
        assert!(api_disabled(
            &json!({"error":{"errors":[{"reason":"accessNotConfigured"}]}})
        ));
    }
}
