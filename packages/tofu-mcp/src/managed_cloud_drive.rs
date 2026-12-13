//! Owner-bound multi-provider native cloud drive transport for the resident
//! `resource_storage` tool (Baidu Netdisk, Quark Drive, Aliyun Drive, 123Pan,
//! AList/OpenList, WebDAV/Nutstore, S3/OSS/COS/R2/MinIO, OneDrive, Dropbox).

use crate::{errors::CallError, network::NetworkClient};
use reqwest::Method;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::cloud_drive::{
    self, CloudDriveConfig, CloudDriveDriver, CloudDriveError, CloudHttpTransport, HttpReply,
    HttpRequest,
};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

struct McpCloudTransport {
    client: Arc<NetworkClient>,
}

impl CloudHttpTransport for McpCloudTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move {
            let method = Method::from_bytes(request.method.as_bytes())
                .map_err(|_| format!("Invalid HTTP method '{}'", request.method))?;
            let url = request.url.as_str();
            let req_headers = request.headers;
            let req_body = request.body;
            let mut reply = client
                .send(url, |http| {
                    let mut builder = http.request(method.clone(), url);
                    for (k, v) in &req_headers {
                        builder = builder.header(k.as_str(), v.as_str());
                    }
                    if !req_body.is_empty() {
                        builder = builder.body(req_body.clone());
                    }
                    builder
                })
                .await
                .map_err(|e| format!("Cloud drive HTTP request failed: {e}"))?;
            let status = reply.status().as_u16();
            let headers = reply
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_owned(), val.to_owned()))
                })
                .collect();
            let mut body = Vec::new();
            while let Some(chunk) = reply
                .chunk()
                .await
                .map_err(|e| format!("Interrupted reading cloud drive stream: {e}"))?
            {
                if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                    body.extend_from_slice(&chunk[..MAX_RESPONSE_BYTES - body.len()]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(HttpReply {
                status,
                headers,
                body,
            })
        })
    }
}

fn map_err(err: CloudDriveError) -> CallError {
    match err {
        CloudDriveError::InvalidInput(m) | CloudDriveError::Unsupported(m) => CallError::Invalid(m),
        CloudDriveError::NotFound(m) => CallError::Invalid(m),
        CloudDriveError::Auth(m) | CloudDriveError::Upstream { message: m, .. } => {
            CallError::Unavailable(m)
        }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(crate) async fn execute(
    client: Arc<NetworkClient>,
    params: &Value,
) -> Result<Value, CallError> {
    let driver_raw = params["driver"]
        .as_str()
        .ok_or_else(|| CallError::Invalid("Missing cloud drive 'driver'.".into()))?;
    let driver = CloudDriveDriver::from_subtype(driver_raw).ok_or_else(|| {
        CallError::Invalid(format!("Unsupported cloud drive driver '{driver_raw}'."))
    })?;
    let action = params["action"]
        .as_str()
        .ok_or_else(|| CallError::Invalid("Missing cloud drive 'action'.".into()))?;
    let resource_id = params["resource_id"].as_str().unwrap_or(driver.as_str());
    let resource_name = params["resource_name"]
        .as_str()
        .unwrap_or(driver.display_name());
    let raw_path = params["path"].as_str().unwrap_or("/");
    let file_id = params["file_id"].as_str().filter(|s| !s.is_empty());

    let cfg = CloudDriveConfig {
        driver,
        endpoint: params["endpoint"].as_str().map(ToOwned::to_owned),
        region: params["region"].as_str().map(ToOwned::to_owned),
        secret: params["secret"].as_str().map(ToOwned::to_owned),
        cached_drive_id: params["cached_drive_id"].as_str().map(ToOwned::to_owned),
    };
    let transport = McpCloudTransport { client };
    let now = now_secs();

    match action {
        "list" => {
            let max_entries = params["max_entries"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(100)
                .clamp(1, 200);
            let entries = cloud_drive::list(&cfg, &transport, raw_path, max_entries, now)
                .await
                .map_err(map_err)?;
            Ok(json!({
                "resource_id": resource_id,
                "resource_name": resource_name,
                "driver": driver.as_str(),
                "path": raw_path,
                "entries": entries,
            }))
        }
        "search" => {
            let query = params["query"]
                .as_str()
                .or_else(|| params["path"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "." && *s != "/")
                .ok_or_else(|| CallError::Invalid("search requires a non-empty query.".into()))?;
            let max_entries = params["max_entries"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let entries = cloud_drive::search(&cfg, &transport, query, max_entries, now)
                .await
                .map_err(map_err)?;
            Ok(json!({
                "resource_id": resource_id,
                "resource_name": resource_name,
                "driver": driver.as_str(),
                "query": query,
                "entries": entries,
            }))
        }
        "stat" => {
            let entry = cloud_drive::stat(&cfg, &transport, raw_path, now)
                .await
                .map_err(map_err)?;
            Ok(match entry {
                Some(e) => json!({
                    "resource_id": resource_id,
                    "resource_name": resource_name,
                    "driver": driver.as_str(),
                    "path": raw_path,
                    "exists": true,
                    "entry": e,
                }),
                None => json!({
                    "resource_id": resource_id,
                    "resource_name": resource_name,
                    "driver": driver.as_str(),
                    "path": raw_path,
                    "exists": false,
                }),
            })
        }
        "read" => {
            let max_bytes = params["max_bytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(65_536)
                .clamp(1, 262_144);
            let res = cloud_drive::read(&cfg, &transport, raw_path, file_id, max_bytes, now)
                .await
                .map_err(map_err)?;
            Ok(json!({
                "resource_id": resource_id,
                "resource_name": resource_name,
                "driver": driver.as_str(),
                "file": res.entry,
                "binary": res.binary,
                "size_bytes": res.size_bytes,
                "truncated": res.truncated,
                "content": res.content,
            }))
        }
        "write" => {
            let content = params["content"]
                .as_str()
                .ok_or_else(|| CallError::Invalid("write requires string 'content'.".into()))?;
            let receipt = cloud_drive::write(&cfg, &transport, raw_path, content.as_bytes(), now)
                .await
                .map_err(map_err)?;
            Ok(json!({
                "resource_id": resource_id,
                "resource_name": resource_name,
                "driver": driver.as_str(),
                "path": receipt.path,
                "id": receipt.id,
                "bytes_written": receipt.bytes_written,
                "ok": receipt.ok,
            }))
        }
        "mkdir" => {
            let receipt = cloud_drive::mkdir(&cfg, &transport, raw_path, now)
                .await
                .map_err(map_err)?;
            Ok(json!({
                "resource_id": resource_id,
                "resource_name": resource_name,
                "driver": driver.as_str(),
                "path": receipt.path,
                "id": receipt.id,
                "is_folder": true,
                "ok": receipt.ok,
            }))
        }
        other => Err(CallError::Invalid(format!(
            "Unsupported cloud drive action '{other}'."
        ))),
    }
}
