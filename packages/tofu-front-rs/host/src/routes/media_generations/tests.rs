use super::*;
use crate::auth::AuthContext;
use crate::push::client::PushClient;
use crate::push::hub::PushHub;
use crate::routes::ApiStoragePort;
use http_body_util::BodyExt;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use tofu_contracts::generated_media_generation::MediaExecutionProtocol;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct FakeRoutingStore {
    doc: Value,
}

impl ApiStoragePort for FakeRoutingStore {
    fn query(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "model_routing.get" => Ok(json!({ "document": self.doc })),
            _ => Ok(json!({})),
        }
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(json!({}))
    }
}

fn owner_ctx(user_id: i64) -> AuthContext {
    AuthContext {
        key_id: format!("session-{user_id}"),
        name: format!("user{user_id}"),
        scopes: BTreeSet::from(["admin".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(user_id),
        account_user_id: String::new(),
        tenant_id: None,
    }
}

async fn read_body_json(resp: Response<BoxBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn sample_v2_doc(base_url: &str, overflow_url: Option<&str>) -> Value {
    let mut providers = vec![json!({
        "provider_id": "oauth_google_gemini",
        "display_name": "Google Gemini OAuth",
        "protocol": "gemini",
        "base_url": base_url
    })];
    let mut accesses = vec![json!({
        "provider_access_id": "acc_gemini",
        "provider_id": "oauth_google_gemini",
        "enabled": true
    })];
    let mut connections = vec![json!({
        "connection_id": "conn_gemini",
        "provider_access_id": "acc_gemini",
        "provider_id": "oauth_google_gemini",
        "base_url": base_url,
        "protocol": "gemini",
        "enabled": true
    })];
    let mut credentials = vec![json!({
        "credential_id": "cred_gemini",
        "provider_access_id": "acc_gemini",
        "provider_id": "oauth_google_gemini",
        "kind": "oauth",
        "enabled": true
    })];

    if let Some(ov_url) = overflow_url {
        providers.push(json!({
            "provider_id": "sub_credit_google_gemini",
            "display_name": "Google Gemini API Credit",
            "protocol": "gemini",
            "base_url": ov_url
        }));
        accesses.push(json!({
            "provider_access_id": "acc_gemini_credit",
            "provider_id": "sub_credit_google_gemini",
            "enabled": true
        }));
        connections.push(json!({
            "connection_id": "conn_gemini_credit",
            "provider_access_id": "acc_gemini_credit",
            "provider_id": "sub_credit_google_gemini",
            "base_url": ov_url,
            "protocol": "gemini",
            "enabled": true
        }));
        credentials.push(json!({
            "credential_id": "cred_gemini_credit",
            "provider_access_id": "acc_gemini_credit",
            "provider_id": "sub_credit_google_gemini",
            "kind": "api_key",
            "enabled": true
        }));
    }

    json!({
        "contract_version": "tofu.model-routing/v2",
        "providers": providers,
        "provider_accesses": accesses,
        "connections": connections,
        "credentials": credentials,
        "offerings": [],
        "deployments": []
    })
}

async fn spawn_mock_http_server(
    handler: impl Fn(&str, &str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            crate::spawn_task(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first_line = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let (status, ct, body) = h(method, path);
                let reason = match status {
                    200 => "OK",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

mod part_a;
mod part_b;
