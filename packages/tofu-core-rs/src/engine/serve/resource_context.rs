//! Compact, zero-secret Turn-1 system context builder for the Unified Resource Hub.
//!
//! Ensures the LLM automatically knows which external compute (Google Colab GPUs),
//! cloud drives / mounted storage (`resource_hub.items.v1`), paired devices, and
//! workspaces are currently attached for the owner—without exposing secrets or
//! adding prompt noise when no resources are configured.

use serde_json::{json, Value};
use std::path::Path;
use tofu_resource_fabric::{
    colab::{Authorization, AUTHORIZATION_NAMESPACE},
    gdrive::{
        Authorization as GdriveAuthorization,
        AUTHORIZATION_NAMESPACE as GDRIVE_AUTHORIZATION_NAMESPACE,
    },
    hub::{CustomResourceRecord, HUB_ITEMS_NAMESPACE},
};
use tofu_storage_client::StorageV2Client;

const MAX_CONTEXT_CHARS: usize = 2_800;

fn list_records(
    client: &StorageV2Client,
    namespace: &str,
    prefix: &str,
    limit: usize,
) -> Vec<Value> {
    let request = json!({
        "namespace": namespace,
        "prefix": prefix,
        "after_key": "",
        "limit": limit,
    });
    match client.query("record.list", request.as_object(), None, None) {
        Ok(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

pub(super) fn build_system_context(
    client: &StorageV2Client,
    data_root: &Path,
    owner_user_id: u64,
    colab_execution_available: bool,
) -> Option<String> {
    let prefix = format!("{owner_user_id}:");
    let mut lines: Vec<String> = Vec::new();
    let mut has_mounted_storage = false;

    // 1. Google Colab status & ready allocations
    let colab_configured = data_root.join("config").join("colab-oauth.json").is_file();
    if colab_configured {
        let auth_req = json!({
            "namespace": AUTHORIZATION_NAMESPACE,
            "key": owner_user_id.to_string(),
            "user_id": owner_user_id,
        });
        let auth_row = client
            .query("record.get", auth_req.as_object(), None, None)
            .ok();
        let active_grant = auth_row
            .as_ref()
            .filter(|row| !row.is_null())
            .and_then(|row| serde_json::from_value::<Authorization>(row["value"].clone()).ok())
            .and_then(|auth| auth.grant);
        if active_grant.is_some() && colab_execution_available {
            // Keep Layer 1 system prompt KV-cache-stable: never embed volatile
            // runtime/allocation IDs here; `resource_execute` auto-reuses ready
            // runtimes and `resource_query` reports live allocation IDs on demand.
            lines.push(
                "- [compute/google_colab] Google Colab: Connected. Call `resource_execute` directly with Python code (omit `allocation_id` to auto-reuse/provision a GPU runtime; call `resource_query` if you need live allocation IDs).".into(),
            );
        }
    }

    // 1b. Native Google Drive (OAuth2 + Drive API v3)
    let gdrive_configured = data_root.join("config").join("gdrive-oauth.json").is_file();
    if gdrive_configured {
        let auth_req = json!({
            "namespace": GDRIVE_AUTHORIZATION_NAMESPACE,
            "key": owner_user_id.to_string(),
            "user_id": owner_user_id,
        });
        let active_grant = client
            .query("record.get", auth_req.as_object(), None, None)
            .ok()
            .filter(|row| !row.is_null())
            .and_then(|row| {
                serde_json::from_value::<GdriveAuthorization>(row["value"].clone()).ok()
            })
            .and_then(|auth| auth.grant);
        if let Some(grant) = active_grant {
            has_mounted_storage = true;
            let acct = grant
                .account_email
                .as_deref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            lines.push(format!(
                "- [storage/google_drive] Google Drive{acct}: Connected via native Drive API v3 (access={}). Call `resource_storage` with `resource_id=\"google_drive\"` (actions: list, search, stat, read, write) to browse, search, read/export Google Docs, or write files directly.",
                grant.access_scope.as_str()
            ));
        }
    }

    // 2. Resource Hub custom items (cloud drives, mounted storage, custom compute/network, subscriptions)
    let mut hub_items: Vec<CustomResourceRecord> =
        list_records(client, HUB_ITEMS_NAMESPACE, &prefix, 200)
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<CustomResourceRecord>(row["value"].clone()).ok()
            })
            .filter(|item| item.enabled)
            .collect();
    hub_items.sort_by(|a, b| a.name.cmp(&b.name));
    for item in hub_items.iter().take(24) {
        let mut details = Vec::new();
        if let Some(mount) = item.mount_path.as_deref().filter(|s| !s.is_empty()) {
            has_mounted_storage = true;
            details.push(format!("mount={mount}"));
        }
        if let Some(endpoint) = item.endpoint.as_deref().filter(|s| !s.is_empty()) {
            details.push(format!("endpoint={endpoint}"));
        }
        if let Some(mode) = item.access_mode {
            details.push(format!("access={mode:?}").to_ascii_lowercase());
        }
        if let Some(sub) = item
            .linked_subscription
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            details.push(format!("sub={sub}"));
        }
        if let Some(notes) = item.notes.as_deref().filter(|s| !s.is_empty()) {
            let clean: String = notes.chars().take(80).collect();
            details.push(format!("notes={clean}"));
        }
        let suffix = if details.is_empty() {
            String::new()
        } else {
            format!(" ({})", details.join("; "))
        };
        lines.push(format!(
            "- [{}/{}] {} [id={}]{}",
            item.category.as_str(),
            item.subtype,
            item.name,
            item.id,
            suffix
        ));
    }

    // 3. Active paired devices / nodes
    let mut paired_names = Vec::new();
    for row in list_records(client, "desktop.node.v1", &prefix, 64) {
        let node = &row["value"];
        if node["owner"].as_u64() != Some(owner_user_id) || node["state"] != "active" {
            continue;
        }
        let name = node["name"]
            .as_str()
            .or_else(|| node["nodeId"].as_str())
            .unwrap_or("node");
        let id = node["nodeId"].as_str().unwrap_or("");
        paired_names.push(format!("{name} ({id})"));
    }
    if !paired_names.is_empty() {
        lines.push(format!(
            "- [nodes] Paired devices: {} (inspect with `resource_query`).",
            paired_names.join(", ")
        ));
    }

    if lines.is_empty() {
        return None;
    }

    let mut out = String::from(
        "[Available User Resources]\nThe user has connected the following external compute, cloud storage, and device resources in their Tofu Resource Hub. Proactively use them when relevant instead of claiming they are unavailable:\n",
    );
    for line in lines {
        if out.len() + line.len() + 180 > MAX_CONTEXT_CHARS {
            out.push_str("- ... (call `resource_query` for full resource list)\n");
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    if has_mounted_storage {
        out.push_str(
            "Tip: Use `resource_storage` (action: list/read/write/stat, resource_id: item id or name) to directly access files inside mounted cloud drives/storage resources above.\n",
        );
    }
    Some(out)
}
