//! Owner-bound Google Colab transport for the resident execution tool.
//! Allocation approval and durable execution receipts stay with the caller.

use crate::{
    errors::CallError,
    network::{NetworkClient, RoutedHttpClient},
    rmcp_session::{auto_lifecycle, MCP_CONNECT_TIMEOUT},
};
use rmcp::{
    model::{CallToolRequestParams, CallToolResult},
    service::ClientServiceExt,
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
};
use serde_json::{json, Value};
use std::{future::Future, sync::Arc};

const MCP: &str = "https://colaboratory.googleapis.com/mcp";
const TOKEN: &str = "https://oauth2.googleapis.com/token";

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, CallError> {
    request[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CallError::Invalid(format!("Missing Colab request field {key}.")))
}

fn unavailable() -> CallError {
    CallError::Unavailable("Google Colab could not confirm the operation.".to_owned())
}

fn payload(result: CallToolResult) -> Result<Value, CallError> {
    if result.is_error == Some(true) {
        return Err(unavailable());
    }
    result
        .structured_content
        .or_else(|| {
            result
                .content
                .first()
                .and_then(|block| block.as_text())
                .and_then(|text| serde_json::from_str(&text.text).ok())
        })
        .filter(Value::is_object)
        .ok_or_else(unavailable)
}

pub(crate) async fn refresh(client: Arc<NetworkClient>, form: &str) -> Result<Value, CallError> {
    let reply = client
        .send(TOKEN, |http| {
            http.post(TOKEN)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.to_owned())
        })
        .await
        .map_err(|_| unavailable())?;
    if !reply.status().is_success() {
        return Err(CallError::Unavailable(
            "Reconnect the Google account in Resources.".into(),
        ));
    }
    reply.json().await.map_err(|_| unavailable())
}

pub(crate) async fn cell(client: Arc<NetworkClient>, request: &Value) -> Result<Value, CallError> {
    let bearer = text(request, "bearer")?;

    let mut config = StreamableHttpClientTransportConfig::with_uri(MCP)
        .auth_header(bearer)
        .max_concurrent_requests(usize::MAX);
    // A replacement MCP session must not replay a Python cell on HTTP 404.
    config.reinit_on_expired_session = false;
    let transport =
        StreamableHttpClientTransport::with_client(RoutedHttpClient { network: client }, config);
    let service = tokio::time::timeout(
        MCP_CONNECT_TIMEOUT,
        ().serve_with_lifecycle(transport, auto_lifecycle()),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    kernel(request, |name, arguments| {
        service.peer().call_tool(
            CallToolRequestParams::new(name)
                .with_arguments(arguments.as_object().expect("literal object").clone()),
        )
    })
    .await
}

async fn kernel<F, E>(
    request: &Value,
    mut call: impl FnMut(&'static str, Value) -> F,
) -> Result<Value, CallError>
where
    F: Future<Output = Result<CallToolResult, E>>,
{
    let runtime = text(request, "runtime")?;
    let session_id = text(request, "session_id")?;
    let source = text(request, "source")?;
    let expected_session = format!("{runtime}/sessions/{session_id}");
    let probe = request["probe"] == true;
    let execution_id = (!probe)
        .then(|| text(request, "execution_id"))
        .transpose()?;
    let session = payload(
        call(
            "create_session",
            json!({"parent":runtime, "sessionId": session_id}),
        )
        .await
        .map_err(|_| unavailable())?,
    )?;
    if session["name"] != expected_session {
        return Err(unavailable());
    }
    let mut args = json!({"session":expected_session, "code":source});
    if let Some(execution_id) = execution_id {
        args["executionId"] = json!(execution_id);
    }
    let result = payload(
        call("execute_code", args)
            .await
            .map_err(|_| unavailable())?,
    )?;
    if result["session"] != expected_session
        || execution_id.is_some_and(|expected| result["executionId"] != expected)
    {
        return Err(unavailable());
    }
    let state = if probe {
        match result["stdout"].as_str().map(str::trim) {
            Some("succeeded") => "succeeded",
            Some("failed") => "failed",
            _ => return Ok(json!({"state":"unknown"})),
        }
    } else if result
        .get("executionError")
        .is_some_and(|error| !error.is_null())
    {
        "failed"
    } else {
        "succeeded"
    };
    let output = (!probe).then(|| json!({
        "stdout":result["stdout"], "stderr":result["stderr"], "result":result["result"],
        "execution_error":result["executionError"], "truncated":result["outputTruncated"] == true,
    }));
    let kernel_closed = call("delete_session", json!({"name":expected_session}))
        .await
        .is_ok_and(|result| result.is_error != Some(true));
    Ok(json!({"state":state, "output":output, "kernel_closed":kernel_closed}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn kernel_calls_exact_google_session_and_closes_only_after_matching_result() {
        let request = json!({
            "runtime":"runtimes/fixture","session_id":"crun-test",
            "execution_id":"test-id","source":"print(42)","probe":false,
        });
        let session = "runtimes/fixture/sessions/crun-test";
        let mut calls = Vec::new();
        let result = kernel(&request, |name, arguments| {
            calls.push((name, arguments));
            let response = match name {
                "create_session" => json!({"name": session}),
                "execute_code" => json!({
                    "session":session,"executionId":"test-id","stdout":"42", "outputTruncated":true,
                }),
                "delete_session" => json!({}),
                _ => panic!("unexpected call"),
            };
            ready(Ok::<_, ()>(CallToolResult::structured(response)))
        })
        .await
        .unwrap();
        assert_eq!(
            calls,
            [
                (
                    "create_session",
                    json!({"parent":"runtimes/fixture","sessionId":"crun-test"})
                ),
                (
                    "execute_code",
                    json!({"session":session,"executionId":"test-id","code":"print(42)"})
                ),
                ("delete_session", json!({"name":session})),
            ]
        );
        assert_eq!(result["state"], "succeeded");
        assert_eq!(result["output"]["stdout"], "42");
        assert_eq!(result["output"]["truncated"], true);
        assert_eq!(result["kernel_closed"], true);

        let result = kernel(&request, |name, _| {
            let response = match name {
                "create_session" => json!({"name":session}),
                "execute_code" => json!({"session":session,"executionId":"wrong"}),
                _ => panic!("an unrelated result cannot authorize cleanup"),
            };
            ready(Ok::<_, ()>(CallToolResult::structured(response)))
        })
        .await;
        assert!(result.is_err());
    }
}
