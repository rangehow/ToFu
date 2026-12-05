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
use tofu_resource_fabric::colab_execution::{inspect_output, normalize_inputs, DownloadFile};

mod files;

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

async fn service(
    client: Arc<NetworkClient>,
    bearer: &str,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, ()>, CallError> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(MCP)
        .auth_header(bearer)
        .max_concurrent_requests(usize::MAX);
    // A replacement MCP session must not replay a Python cell on HTTP 404.
    config.reinit_on_expired_session = false;
    let transport =
        StreamableHttpClientTransport::with_client(RoutedHttpClient { network: client }, config);
    tokio::time::timeout(
        MCP_CONNECT_TIMEOUT,
        ().serve_with_lifecycle(transport, auto_lifecycle()),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())
}

pub(crate) async fn cell(client: Arc<NetworkClient>, request: &Value) -> Result<Value, CallError> {
    let bearer = text(request, "bearer")?;
    let mut request = request.clone();
    let inputs = if let Some(inputs) = request.get("inputs") {
        if request["probe"] != false {
            return Err(unavailable());
        }
        let inputs = normalize_inputs(inputs.clone()).map_err(CallError::Invalid)?;
        let uploaded = async {
            let connection =
                files::Connection::open(&client, text(&request, "runtime")?, bearer).await?;
            connection
                .upload(
                    text(&request, "workspace")?,
                    text(&request, "session_id")?,
                    inputs,
                )
                .await
        }
        .await;
        let receipts = match uploaded {
            Ok(receipts) => receipts,
            Err(error) => {
                return Ok(json!({
                    "state":"failed", "kernel_closed":true,
                    "output":{"phase":"input_transfer", "message":error.message()}
                }))
            }
        };
        let manifest = serde_json::to_string(&receipts).expect("file receipts serialize");
        let literal = serde_json::to_string(&manifest).expect("manifest literal serializes");
        request["source"] = json!(format!(
            "_tofu_colab_inputs = __import__(\"json\").loads({literal})\n{}",
            text(&request, "source")?,
        ));
        receipts
    } else {
        Vec::new()
    };
    let service = service(client, bearer).await?;
    let mut receipt = kernel(&request, |name, arguments| {
        service.peer().call_tool(
            CallToolRequestParams::new(name)
                .with_arguments(arguments.as_object().expect("literal object").clone()),
        )
    })
    .await?;
    if !inputs.is_empty() {
        receipt["inputs"] = json!(inputs);
    }
    Ok(receipt)
}

pub(crate) async fn download(
    client: Arc<NetworkClient>,
    request: &Value,
) -> Result<Value, CallError> {
    let runtime = text(request, "runtime")?;
    let bearer = text(request, "bearer")?;
    let run = text(request, "run_id")?;
    let file: DownloadFile =
        serde_json::from_value(request["download"].clone()).map_err(|_| unavailable())?;
    let workspace = text(request, "workspace")?;
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| unavailable())?;
    let id = u128::from_be_bytes(id);
    let session_id = format!("transfer-{id:032x}");
    let source = inspect_output(
        run,
        request["shared_files"] == true,
        &file.path,
        &session_id,
    )
    .map_err(CallError::Invalid)?;
    let connection = files::Connection::open(&client, runtime, bearer).await?;
    let service = service(Arc::clone(&client), bearer).await?;
    let call = |name: &'static str, args: Value| {
        service.peer().call_tool(
            CallToolRequestParams::new(name)
                .with_arguments(args.as_object().expect("literal object").clone()),
        )
    };
    let expected = format!("{runtime}/sessions/{session_id}");
    let created = payload(
        call(
            "create_session",
            json!({
                "parent":runtime, "sessionId":session_id,
            }),
        )
        .await
        .map_err(|_| unavailable())?,
    )?;
    if created["name"] != expected {
        return Err(unavailable());
    }
    let inspected = call("execute_code", json!({"session":expected, "code":source})).await;
    let _ = call("delete_session", json!({"name":expected})).await;
    let inspected = inspected.map_err(|_| unavailable()).and_then(payload);
    let result = match inspected {
        Ok(inspected) if inspected["session"] == expected => {
            if inspected["executionError"].is_null() {
                inspected["stdout"]
                    .as_str()
                    .ok_or_else(unavailable)
                    .and_then(|stdout| {
                        files::RemoteFile::parse(stdout, run, &file.path, &session_id)
                    })
            } else {
                Err(CallError::Invalid(
                    "Choose a regular output file within this Colab run.".into(),
                ))
            }
        }
        _ => Err(unavailable()),
    };
    // The staging name is allocated by this invocation, even if inspection lost its reply.
    let staged = result.as_ref().map_or(true, |remote| remote.temporary);
    let receipt = match result {
        Ok(remote) => connection.download(workspace, file.to, remote).await,
        Err(error) => Err(error),
    };
    if staged {
        connection.remove_snapshot(&session_id).await;
    }
    receipt.map(|file| json!({"run_id":run, "file":file}))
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
