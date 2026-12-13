//! Owner-bound Google Drive API v3 transport for the resident `resource_storage`
//! tool (zero rclone / zero FUSE required).

use crate::{errors::CallError, network::NetworkClient};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;
use tofu_resource_fabric::gdrive::{self, DriveEntry, FOLDER_MIME_TYPE};

const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const MAX_DOWNLOAD_BYTES: usize = 8 * 1024 * 1024;

fn str_field<'a>(params: &'a Value, key: &str) -> Result<&'a str, CallError> {
    params[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| CallError::Invalid(format!("Missing Google Drive field '{key}'.")))
}

fn unavailable(detail: &str) -> CallError {
    CallError::Unavailable(detail.to_owned())
}

pub(crate) async fn refresh(client: Arc<NetworkClient>, form: &str) -> Result<Value, CallError> {
    let reply = client
        .send(TOKEN_ENDPOINT, |http| {
            http.post(TOKEN_ENDPOINT)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.to_owned())
        })
        .await
        .map_err(|_| unavailable("Could not reach Google OAuth token endpoint."))?;
    if !reply.status().is_success() {
        return Err(unavailable(
            "Google Drive authorization expired; reconnect Google Drive in Resources.",
        ));
    }
    reply
        .json()
        .await
        .map_err(|_| unavailable("Invalid token response from Google OAuth."))
}

async fn send_json(
    client: &Arc<NetworkClient>,
    bearer: &str,
    method: Method,
    url: &str,
    body: Option<Value>,
) -> Result<(reqwest::StatusCode, Value), CallError> {
    let reply = client
        .send(url, |http| {
            let mut req = http.request(method.clone(), url).bearer_auth(bearer);
            if let Some(ref b) = body {
                req = req.json(b);
            }
            req
        })
        .await
        .map_err(|_| unavailable("Could not reach Google Drive API."))?;
    let status = reply.status();
    let json = reply.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, json))
}

async fn send_bytes(
    client: &Arc<NetworkClient>,
    bearer: &str,
    url: &str,
) -> Result<(reqwest::StatusCode, Vec<u8>), CallError> {
    let mut reply = client
        .send(url, |http| http.get(url).bearer_auth(bearer))
        .await
        .map_err(|_| unavailable("Could not download file from Google Drive API."))?;
    let status = reply.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = reply
        .chunk()
        .await
        .map_err(|_| unavailable("Interrupted while reading Google Drive stream."))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
            bytes.extend_from_slice(&chunk[..MAX_DOWNLOAD_BYTES - bytes.len()]);
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

async fn resolve_entry(
    client: &Arc<NetworkClient>,
    bearer: &str,
    raw_path: &str,
) -> Result<Option<DriveEntry>, CallError> {
    let trimmed = raw_path.trim();
    if let Some(id) = trimmed.strip_prefix("id:") {
        let Some(url) = gdrive::file_metadata_url(id.trim()) else {
            return Err(CallError::Invalid("Invalid Google Drive file ID.".into()));
        };
        let (st, body) = send_json(client, bearer, Method::GET, url.as_str(), None).await?;
        if st == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !st.is_success() {
            return Err(unavailable("Google Drive metadata lookup failed."));
        }
        return Ok(gdrive::parse_entry(&body));
    }

    let segments =
        gdrive::split_drive_path(trimmed).map_err(|e| CallError::Invalid(e.to_owned()))?;
    if segments.is_empty() {
        return Ok(Some(DriveEntry {
            id: "root".into(),
            name: "My Drive".into(),
            mime_type: FOLDER_MIME_TYPE.into(),
            is_folder: true,
            size_bytes: None,
            modified_time: None,
            web_view_link: None,
        }));
    }

    let mut parent = "root".to_owned();
    let mut current: Option<DriveEntry> = None;
    for (idx, seg) in segments.iter().enumerate() {
        let url = gdrive::list_files_url(Some(&parent), None, Some(seg), 10);
        let (st, body) = send_json(client, bearer, Method::GET, url.as_str(), None).await?;
        if st == reqwest::StatusCode::UNAUTHORIZED {
            return Err(unavailable(
                "Google Drive authorization expired; reconnect in Resources.",
            ));
        }
        if !st.is_success() {
            return Err(unavailable("Google Drive path lookup failed."));
        }
        let entries = gdrive::parse_file_list(&body);
        let expect_folder = idx + 1 < segments.len();
        let found = entries
            .into_iter()
            .find(|e| if expect_folder { e.is_folder } else { true });
        match found {
            Some(entry) => {
                parent = entry.id.clone();
                current = Some(entry);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

async fn ensure_folder_path(
    client: &Arc<NetworkClient>,
    bearer: &str,
    segments: &[String],
) -> Result<String, CallError> {
    let mut parent = "root".to_owned();
    for seg in segments {
        let url = gdrive::list_files_url(Some(&parent), None, Some(seg), 10);
        let (st, body) = send_json(client, bearer, Method::GET, url.as_str(), None).await?;
        if !st.is_success() {
            return Err(unavailable("Google Drive folder lookup failed."));
        }
        let existing = gdrive::parse_file_list(&body)
            .into_iter()
            .find(|e| e.is_folder);
        if let Some(dir) = existing {
            parent = dir.id;
            continue;
        }
        let create_url = gdrive::create_folder_url();
        let (cst, cbody) = send_json(
            client,
            bearer,
            Method::POST,
            create_url.as_str(),
            Some(json!({
                "name": seg,
                "mimeType": FOLDER_MIME_TYPE,
                "parents": [parent],
            })),
        )
        .await?;
        if !cst.is_success() {
            return Err(unavailable("Failed to create folder in Google Drive."));
        }
        let Some(created) = gdrive::parse_entry(&cbody) else {
            return Err(unavailable(
                "Google Drive returned invalid folder metadata.",
            ));
        };
        parent = created.id;
    }
    Ok(parent)
}

pub(crate) async fn execute(
    client: Arc<NetworkClient>,
    params: &Value,
) -> Result<Value, CallError> {
    let bearer = str_field(params, "bearer")?;
    let action = str_field(params, "action")?;
    let raw_path = params["path"].as_str().unwrap_or(".");

    match action {
        "list" => {
            let max_entries = params["max_entries"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(100)
                .clamp(1, 200);
            let Some(folder) = resolve_entry(&client, bearer, raw_path).await? else {
                return Err(CallError::Invalid(format!(
                    "Google Drive folder '{raw_path}' was not found."
                )));
            };
            if !folder.is_folder {
                return Err(CallError::Invalid(format!(
                    "'{raw_path}' in Google Drive is a file, not a folder."
                )));
            }
            let url = gdrive::list_files_url(Some(&folder.id), None, None, max_entries);
            let (st, body) = send_json(&client, bearer, Method::GET, url.as_str(), None).await?;
            if !st.is_success() {
                return Err(unavailable("Google Drive list failed."));
            }
            let files = gdrive::parse_file_list(&body);
            let entries: Vec<Value> = files
                .into_iter()
                .map(|f| {
                    json!({
                        "id": f.id,
                        "name": f.name,
                        "kind": if f.is_folder { "dir" } else { "file" },
                        "mime_type": f.mime_type,
                        "size_bytes": f.size_bytes.unwrap_or(0),
                        "modified_time": f.modified_time,
                        "web_view_link": f.web_view_link,
                    })
                })
                .collect();
            Ok(json!({
                "resource_id": "gdrive:managed",
                "resource_name": "Google Drive",
                "folder_id": folder.id,
                "path": raw_path,
                "entries": entries,
            }))
        }
        "search" => {
            let query = params["query"]
                .as_str()
                .or_else(|| params["path"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != ".")
                .ok_or_else(|| {
                    CallError::Invalid("search requires a non-empty query or path.".into())
                })?;
            let max_entries = params["max_entries"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let url = gdrive::list_files_url(None, Some(query), None, max_entries);
            let (st, body) = send_json(&client, bearer, Method::GET, url.as_str(), None).await?;
            if !st.is_success() {
                return Err(unavailable("Google Drive search failed."));
            }
            let files = gdrive::parse_file_list(&body);
            let entries: Vec<Value> = files
                .into_iter()
                .map(|f| {
                    json!({
                        "id": f.id,
                        "name": f.name,
                        "kind": if f.is_folder { "dir" } else { "file" },
                        "mime_type": f.mime_type,
                        "size_bytes": f.size_bytes.unwrap_or(0),
                        "modified_time": f.modified_time,
                        "web_view_link": f.web_view_link,
                    })
                })
                .collect();
            Ok(json!({
                "resource_id": "gdrive:managed",
                "resource_name": "Google Drive",
                "query": query,
                "entries": entries,
            }))
        }
        "stat" => match resolve_entry(&client, bearer, raw_path).await? {
            Some(entry) => Ok(json!({
                "resource_id": "gdrive:managed",
                "resource_name": "Google Drive",
                "path": raw_path,
                "exists": true,
                "id": entry.id,
                "name": entry.name,
                "kind": if entry.is_folder { "dir" } else { "file" },
                "mime_type": entry.mime_type,
                "size_bytes": entry.size_bytes.unwrap_or(0),
                "modified_time": entry.modified_time,
                "web_view_link": entry.web_view_link,
            })),
            None => Ok(json!({
                "resource_id": "gdrive:managed",
                "resource_name": "Google Drive",
                "path": raw_path,
                "exists": false,
            })),
        },
        "read" => {
            let max_bytes = params["max_bytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(65_536)
                .clamp(1, 262_144);
            let Some(entry) = resolve_entry(&client, bearer, raw_path).await? else {
                return Err(CallError::Invalid(format!(
                    "File '{raw_path}' was not found in Google Drive."
                )));
            };
            if entry.is_folder {
                return Err(CallError::Invalid(format!(
                    "'{raw_path}' is a Google Drive folder; use action='list' instead."
                )));
            }
            let (dl_url, exported_mime) =
                if let Some((mime, _)) = gdrive::workspace_export_format(&entry.mime_type) {
                    (gdrive::file_export_url(&entry.id, mime), Some(mime))
                } else {
                    (gdrive::file_download_url(&entry.id), None)
                };
            let Some(url) = dl_url else {
                return Err(CallError::Invalid(
                    "Unsupported Google Drive file type.".into(),
                ));
            };
            let (st, bytes) = send_bytes(&client, bearer, url.as_str()).await?;
            if !st.is_success() {
                return Err(unavailable(&format!(
                    "Google Drive download failed (HTTP {}).",
                    st.as_u16()
                )));
            }
            let total_bytes = bytes.len();
            let truncated = total_bytes > max_bytes;
            let slice = &bytes[..total_bytes.min(max_bytes)];
            if slice.iter().take(8192).any(|&b| b == 0) {
                return Ok(json!({
                    "resource_id": "gdrive:managed",
                    "resource_name": "Google Drive",
                    "id": entry.id,
                    "path": raw_path,
                    "mime_type": entry.mime_type,
                    "binary": true,
                    "size_bytes": total_bytes,
                }));
            }
            Ok(json!({
                "resource_id": "gdrive:managed",
                "resource_name": "Google Drive",
                "id": entry.id,
                "name": entry.name,
                "path": raw_path,
                "mime_type": entry.mime_type,
                "exported_mime": exported_mime,
                "size_bytes": total_bytes,
                "truncated": truncated,
                "content": String::from_utf8_lossy(slice),
            }))
        }
        "write" => {
            let content = params["content"]
                .as_str()
                .ok_or_else(|| CallError::Invalid("write requires string 'content'.".into()))?;
            let segments =
                gdrive::split_drive_path(raw_path).map_err(|e| CallError::Invalid(e.to_owned()))?;
            let Some((file_name, dir_segments)) = segments.split_last() else {
                return Err(CallError::Invalid(
                    "Specify a file path inside Google Drive to write.".into(),
                ));
            };
            let parent_id = ensure_folder_path(&client, bearer, dir_segments).await?;
            let lookup_url = gdrive::list_files_url(Some(&parent_id), None, Some(file_name), 5);
            let (lst, lbody) =
                send_json(&client, bearer, Method::GET, lookup_url.as_str(), None).await?;
            if !lst.is_success() {
                return Err(unavailable("Google Drive lookup failed before write."));
            }
            let existing = gdrive::parse_file_list(&lbody)
                .into_iter()
                .find(|e| !e.is_folder);
            let boundary = "tofu_gdrive_boundary_7f3a91c2";
            let (method, upload_url, parent_for_meta) = match existing {
                Some(ref item) => (
                    Method::PATCH,
                    gdrive::upload_multipart_url(Some(&item.id))
                        .ok_or_else(|| CallError::Invalid("Invalid Drive file ID.".into()))?,
                    None,
                ),
                None => (
                    Method::POST,
                    gdrive::upload_multipart_url(None).expect("fixed upload URL"),
                    Some(parent_id.as_str()),
                ),
            };
            let payload = gdrive::build_multipart_upload(
                boundary,
                file_name,
                parent_for_meta,
                "text/plain; charset=utf-8",
                content.as_bytes(),
            );
            let content_type = format!("multipart/related; boundary={boundary}");
            let reply = client
                .send(upload_url.as_str(), |http| {
                    http.request(method.clone(), upload_url.as_str())
                        .bearer_auth(bearer)
                        .header("content-type", content_type.as_str())
                        .body(payload.clone())
                })
                .await
                .map_err(|_| unavailable("Could not upload file to Google Drive."))?;
            let status = reply.status();
            let body = reply.json::<Value>().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(unavailable(&format!(
                    "Google Drive upload failed (HTTP {}).",
                    status.as_u16()
                )));
            }
            let entry = gdrive::parse_entry(&body);
            Ok(json!({
                "resource_id": "gdrive:managed",
                "resource_name": "Google Drive",
                "id": entry.as_ref().map(|e| e.id.as_str()),
                "path": raw_path,
                "bytes_written": content.len(),
                "web_view_link": entry.and_then(|e| e.web_view_link),
                "ok": true,
            }))
        }
        other => Err(CallError::Invalid(format!(
            "Unsupported Google Drive action '{other}'."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callback::BindingCalls;
    use async_trait::async_trait;
    use std::sync::Mutex;

    /// Fail-closed authority stub: returns a controlled route-authority refusal
    /// or a dead loopback proxy so zero external network I/O can ever occur.
    struct HermeticAuthority {
        mode: AuthorityMode,
        requested_urls: Mutex<Vec<String>>,
    }

    enum AuthorityMode {
        RefuseAuthority(&'static str),
        DeadLoopbackProxy(u16),
    }

    impl HermeticAuthority {
        fn refusing(message: &'static str) -> Arc<Self> {
            Arc::new(Self {
                mode: AuthorityMode::RefuseAuthority(message),
                requested_urls: Mutex::new(Vec::new()),
            })
        }

        fn dead_proxy() -> Arc<Self> {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
            let dead_port = listener.local_addr().expect("local addr").port();
            drop(listener);
            Arc::new(Self {
                mode: AuthorityMode::DeadLoopbackProxy(dead_port),
                requested_urls: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl BindingCalls for HermeticAuthority {
        async fn ask(&self, method: &str, params: Value) -> Result<Value, CallError> {
            match method {
                "network.route_candidates" => {
                    if let Some(url) = params.get("url").and_then(Value::as_str) {
                        self.requested_urls.lock().unwrap().push(url.to_owned());
                    }
                    match self.mode {
                        AuthorityMode::RefuseAuthority(msg) => {
                            Err(CallError::Unavailable(msg.into()))
                        }
                        AuthorityMode::DeadLoopbackProxy(port) => Ok(json!([{
                            "route_id": "dead-proxy",
                            "mode": "proxy",
                            "proxy_url": format!("http://127.0.0.1:{port}"),
                        }])),
                    }
                }
                "network.report" => Ok(Value::Null),
                other => Err(CallError::Unavailable(format!("unexpected {other}"))),
            }
        }
    }

    fn client(authority: Arc<HermeticAuthority>) -> Arc<NetworkClient> {
        Arc::new(NetworkClient::exact(authority, None))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn execute_rejects_missing_fields_unsupported_actions_and_unsafe_paths_before_network() {
        let auth = HermeticAuthority::refusing("must not touch network");
        let net = client(auth.clone());

        // Missing or empty bearer/action fails closed with Invalid.
        let missing_bearer = execute(net.clone(), &json!({"action": "list"}))
            .await
            .unwrap_err();
        assert_eq!(missing_bearer.kind(), "invalid");
        assert_eq!(
            missing_bearer.message(),
            "Missing Google Drive field 'bearer'."
        );

        let empty_bearer = execute(net.clone(), &json!({"bearer": "", "action": "list"}))
            .await
            .unwrap_err();
        assert_eq!(empty_bearer.kind(), "invalid");
        assert_eq!(
            empty_bearer.message(),
            "Missing Google Drive field 'bearer'."
        );

        let missing_action = execute(net.clone(), &json!({"bearer": "tok"}))
            .await
            .unwrap_err();
        assert_eq!(missing_action.kind(), "invalid");
        assert_eq!(
            missing_action.message(),
            "Missing Google Drive field 'action'."
        );

        // Unsupported action fails closed naming the action.
        let bad_action = execute(net.clone(), &json!({"bearer": "tok", "action": "delete"}))
            .await
            .unwrap_err();
        assert_eq!(bad_action.kind(), "invalid");
        assert_eq!(
            bad_action.message(),
            "Unsupported Google Drive action 'delete'."
        );

        // Search refuses empty or "." query.
        for params in [
            json!({"bearer": "tok", "action": "search"}),
            json!({"bearer": "tok", "action": "search", "query": "   "}),
            json!({"bearer": "tok", "action": "search", "path": "."}),
        ] {
            let err = execute(net.clone(), &params).await.unwrap_err();
            assert_eq!(err.kind(), "invalid");
            assert_eq!(err.message(), "search requires a non-empty query or path.");
        }

        // Write refuses missing content and root path.
        let no_content = execute(
            net.clone(),
            &json!({"bearer": "tok", "action": "write", "path": "notes.txt"}),
        )
        .await
        .unwrap_err();
        assert_eq!(no_content.kind(), "invalid");
        assert_eq!(no_content.message(), "write requires string 'content'.");

        let root_write = execute(
            net.clone(),
            &json!({"bearer": "tok", "action": "write", "path": ".", "content": "hi"}),
        )
        .await
        .unwrap_err();
        assert_eq!(root_write.kind(), "invalid");
        assert_eq!(
            root_write.message(),
            "Specify a file path inside Google Drive to write."
        );

        // Path traversal ("..") and invalid id: references are refused before any HTTP call.
        for bad_path in ["../secret.txt", "docs/../../etc/passwd"] {
            let err = execute(
                net.clone(),
                &json!({"bearer": "tok", "action": "read", "path": bad_path}),
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), "invalid", "path={bad_path}");
            assert!(
                err.message().contains(".."),
                "expected traversal error for {bad_path}, got: {}",
                err.message()
            );
        }

        for bad_id in ["id:", "id:   ", "id:bad/id", "id:has spaces"] {
            let err = execute(
                net.clone(),
                &json!({"bearer": "tok", "action": "stat", "path": bad_id}),
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), "invalid", "id={bad_id}");
            assert_eq!(err.message(), "Invalid Google Drive file ID.");
        }

        // Reading root "." (which resolves locally to My Drive folder) fails without network.
        let read_root = execute(
            net.clone(),
            &json!({"bearer": "tok", "action": "read", "path": "."}),
        )
        .await
        .unwrap_err();
        assert_eq!(read_root.kind(), "invalid");
        assert_eq!(
            read_root.message(),
            "'.' is a Google Drive folder; use action='list' instead."
        );

        // Stat on root "." resolves locally without hitting the network.
        let stat_root = execute(
            net.clone(),
            &json!({"bearer": "tok", "action": "stat", "path": "."}),
        )
        .await
        .expect("stat on root succeeds locally");
        assert_eq!(stat_root["exists"], json!(true));
        assert_eq!(stat_root["id"], json!("root"));
        assert_eq!(stat_root["kind"], json!("dir"));
        assert_eq!(stat_root["name"], json!("My Drive"));

        // Prove none of the validation/root paths attempted any network route lookup.
        assert!(
            auth.requested_urls.lock().unwrap().is_empty(),
            "unexpected network attempts: {:?}",
            auth.requested_urls.lock().unwrap()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refresh_and_api_operations_classify_transport_and_authority_failures_as_unavailable() {
        let auth = HermeticAuthority::dead_proxy();
        let net = client(auth.clone());

        // Token refresh failure over unreachable loopback proxy reports exact CallError::Unavailable.
        let refresh_err = refresh(net.clone(), "grant_type=refresh_token&refresh_token=r")
            .await
            .unwrap_err();
        assert!(
            matches!(refresh_err, CallError::Unavailable(_)),
            "expected CallError::Unavailable, got {refresh_err:?}"
        );
        assert_eq!(
            refresh_err.message(),
            "Could not reach Google OAuth token endpoint."
        );
        // NetworkClient queries route candidates initially and once on failover refresh.
        assert_eq!(
            auth.requested_urls.lock().unwrap().as_slice(),
            &[TOKEN_ENDPOINT.to_owned(), TOKEN_ENDPOINT.to_owned()]
        );

        // List / search / id-stat map unreachable API failures to Unavailable without leaking bearer.
        let secret_bearer = "ya29.super-secret-bearer-token";
        for (action, params) in [
            (
                "list",
                json!({"bearer": secret_bearer, "action": "list", "path": "."}),
            ),
            (
                "search",
                json!({"bearer": secret_bearer, "action": "search", "query": "budget"}),
            ),
            (
                "stat-id",
                json!({"bearer": secret_bearer, "action": "stat", "path": "id:file123"}),
            ),
            (
                "write",
                json!({"bearer": secret_bearer, "action": "write", "path": "dir/file.txt", "content": "x"}),
            ),
        ] {
            let err = execute(net.clone(), &params).await.unwrap_err();
            assert!(
                matches!(err, CallError::Unavailable(_)),
                "action={action}: expected CallError::Unavailable, got {err:?}"
            );
            assert_eq!(
                err.message(),
                "Could not reach Google Drive API.",
                "action={action}"
            );
            assert!(
                !err.message().contains(secret_bearer),
                "bearer token leaked into error: {}",
                err.message()
            );
        }
    }
}
