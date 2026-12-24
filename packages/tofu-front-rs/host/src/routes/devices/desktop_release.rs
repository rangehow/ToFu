use crate::auth::{AuthContext, PROCESS_AGENT_KEY_ID};
use crate::routes::{
    now_seconds, parse_json_body, query_param, require_owner_id, serve_conditional_file,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_not_found,
    v4_problem_with_code, v4_problem_with_extensions, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self};
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;
use tofu_core_utils::self_update::parse_semver;

use super::node_registry::*;
use super::policy::*;
use super::{dispatch, distribution};

pub(super) fn desktop_dist_dir(routes: &NativeRoutes) -> PathBuf {
    if let Ok(raw) = std::env::var("TOFU_DESKTOP_DIST_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    routes.data_dir().join("desktop_dist")
}

pub(super) enum DistJsonReadError {
    NotFound,
    Rejected,
}

/// Open a desktop distribution metadata JSON file without following symlinks,
/// verify `fstat` reports a regular file, and read bounded by
/// `crate::MAX_NATIVE_JSON_BODY_BYTES`.
pub(super) fn read_bounded_dist_json(path: &Path) -> Result<Vec<u8>, DistJsonReadError> {
    use std::io::Read;

    let max_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES;
    let limit_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::io::Errno;

        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        match open(path, flags, Mode::empty()) {
            Ok(fd) => fs::File::from(fd),
            Err(Errno::NOENT) => return Err(DistJsonReadError::NotFound),
            Err(_) => return Err(DistJsonReadError::Rejected),
        }
    };
    #[cfg(not(unix))]
    let file = {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(DistJsonReadError::Rejected),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(DistJsonReadError::NotFound);
            }
            Err(_) => return Err(DistJsonReadError::Rejected),
        }
        match fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(DistJsonReadError::NotFound);
            }
            Err(_) => return Err(DistJsonReadError::Rejected),
        }
    };
    let meta = file.metadata().map_err(|_| DistJsonReadError::Rejected)?;
    if !meta.is_file() || meta.len() > limit_u64 {
        return Err(DistJsonReadError::Rejected);
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| DistJsonReadError::Rejected)?;
    if bytes.len() > max_bytes {
        return Err(DistJsonReadError::Rejected);
    }
    Ok(bytes)
}

pub(super) fn load_desktop_dist_manifest(dist_dir: &Path) -> Map<String, Value> {
    let manifest_path = dist_dir.join("manifest.json");
    let mut manifest = match read_bounded_dist_json(&manifest_path) {
        Ok(raw) => match serde_json::from_slice::<Map<String, Value>>(&raw) {
            Ok(manifest) => manifest,
            Err(_) => return Map::new(),
        },
        Err(DistJsonReadError::NotFound) => Map::new(),
        Err(DistJsonReadError::Rejected) => return Map::new(),
    };
    // The native builder publishes one adjacent attestation per bundle. Only
    // discover these inside the operator's distribution directory. A manifest
    // entry (including a quarantine or pinned release digest) always wins.
    if let Ok(files) = fs::read_dir(dist_dir) {
        let Some(artifacts) = manifest
            .entry("artifacts")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        else {
            return manifest;
        };
        for file in files.flatten() {
            let Ok(name) = file.file_name().into_string() else {
                continue;
            };
            let Some(bundle) = name.strip_suffix(".attestation.json") else {
                continue;
            };
            if artifacts.contains_key(bundle)
                || !is_safe_dist_artifact_name(bundle)
                || !file.file_type().is_ok_and(|kind| kind.is_file())
            {
                continue;
            }
            if let Some(entry) = distribution::builder_attestation(&file.path(), bundle) {
                artifacts.insert(bundle.to_owned(), entry);
            }
        }
    }
    manifest
}

fn expected_build_format(os: &str) -> &'static str {
    if os == "windows" {
        "exe"
    } else {
        "tar.gz"
    }
}

fn build_execution_note(os: &str) -> &'static str {
    if os == "windows" {
        "tofu-server does not compile Windows binaries in-process; build the native Windows EXE installer via GitHub Actions (.github/workflows/desktop.yml) or scripts/build_desktop_bundle.sh on Windows."
    } else {
        "tofu-server does not build desktop bundles in-process; run scripts/build_desktop_bundle.sh on this host or GitHub Actions (.github/workflows/desktop.yml) to produce an attested native Rust bundle."
    }
}

fn desktop_builder_unavailable_problem(
    method: &Method,
    os: &str,
    kind: &str,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let mut extensions = Map::new();
    extensions.insert("os".to_owned(), json!(os));
    extensions.insert("kind".to_owned(), json!(kind));
    extensions.insert("state".to_owned(), json!("unavailable"));
    extensions.insert("execution_mode".to_owned(), json!("external_workflow"));
    extensions.insert("in_process_builder".to_owned(), json!(false));
    extensions.insert(
        "runtime_kind".to_owned(),
        json!(distribution::RUNTIME_KIND_RUST_NATIVE),
    );
    extensions.insert(
        "expected_format".to_owned(),
        json!(expected_build_format(os)),
    );
    v4_problem_with_extensions(
        method,
        StatusCode::NOT_IMPLEMENTED,
        "desktop_builder_unavailable",
        "Not Implemented",
        build_execution_note(os),
        path,
        request_id,
        &extensions,
    )
}

fn enrich_build_descriptor(mut value: Value, os: &str) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.entry("execution_mode".to_owned())
            .or_insert_with(|| json!("external_workflow"));
        obj.entry("in_process_builder".to_owned())
            .or_insert_with(|| json!(false));
        obj.entry("runtime_kind".to_owned())
            .or_insert_with(|| json!(distribution::RUNTIME_KIND_RUST_NATIVE));
        obj.entry("expected_format".to_owned())
            .or_insert_with(|| json!(expected_build_format(os)));
        if obj.get("state").and_then(Value::as_str) == Some("queued") {
            obj.entry("note".to_owned())
                .or_insert_with(|| json!(build_execution_note(os)));
        }
    }
    value
}

pub(super) async fn handle_desktop_build(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let dist_dir = desktop_dist_dir(routes);
    let data = crate::spawn_blocking(move || {
        let manifest = load_desktop_dist_manifest(&dist_dir);
        let linux = enrich_build_descriptor(
            manifest
                .get("build")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"state": "idle"})),
            "linux",
        );
        let windows = enrich_build_descriptor(
            manifest
                .get("winbuild")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"state": "idle"})),
            "windows",
        );
        json!({
            "linux": linux,
            "windows": windows,
            "execution_mode": "external_workflow",
            "in_process_builder": false,
        })
    })
    .await
    .unwrap_or_else(|_| {
        json!({
            "linux": enrich_build_descriptor(json!({"state": "idle"}), "linux"),
            "windows": enrich_build_descriptor(json!({"state": "idle"}), "windows"),
            "execution_mode": "external_workflow",
            "in_process_builder": false,
        })
    });

    v4_conditional_read_response(method, headers, &data, request_id)
}

pub(super) async fn handle_desktop_build_start(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_os = match parsed.get("os") {
        None | Some(Value::Null) => "linux".to_owned(),
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                "linux".to_owned()
            } else {
                trimmed
            }
        }
        Some(_) => {
            return v4_bad_request(
                method,
                "os must be one of: linux, windows",
                path,
                request_id,
            )
        }
    };
    if !matches!(raw_os.as_str(), "linux" | "windows") {
        return v4_bad_request(
            method,
            "os must be one of: linux, windows",
            path,
            request_id,
        );
    }
    let kind = if raw_os == "linux" {
        "full".to_owned()
    } else {
        match parsed.get("kind") {
            None | Some(Value::Null) => "full".to_owned(),
            Some(Value::String(s)) => {
                let trimmed = s.trim().to_ascii_lowercase();
                if trimmed.is_empty() {
                    "full".to_owned()
                } else {
                    trimmed
                }
            }
            Some(_) => {
                return v4_bad_request(method, "kind must be one of: full", path, request_id)
            }
        }
    };
    if kind != "full" {
        return v4_bad_request(method, "kind must be one of: full", path, request_id);
    }

    // No in-process or queue-draining builder exists; refuse truthfully without
    // writing a phantom `queued` record into `desktop_dist/manifest.json`.
    desktop_builder_unavailable_problem(method, &raw_os, &kind, path, request_id)
}

pub(super) fn is_safe_dist_artifact_name(filename: &str) -> bool {
    if filename.is_empty() || filename != filename.trim() || filename.len() > 240 {
        return false;
    }
    let lower = filename.to_ascii_lowercase();
    if filename == "."
        || filename == ".."
        || lower == "manifest.json"
        || lower == "manifest.json.lock"
        || lower.ends_with(".part")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains(':')
        || filename.bytes().any(|b| b < 32)
    {
        return false;
    }
    Path::new(filename).file_name().and_then(|s| s.to_str()) == Some(filename)
}

pub(super) fn resolve_dist_artifact(dist_dir: &Path, filename: &str) -> Option<(PathBuf, u64)> {
    if !is_safe_dist_artifact_name(filename) {
        return None;
    }
    let target = dist_dir.join(filename);
    let metadata = fs::symlink_metadata(&target).ok()?;
    metadata.is_file().then_some((target, metadata.len()))
}

pub(super) async fn handle_desktop_download(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    filename: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    if !is_safe_dist_artifact_name(filename) {
        return v4_not_found(method, "not_found", path, request_id);
    }
    let dist_dir = desktop_dist_dir(routes);
    let fname = filename.to_owned();
    enum DownloadResolution {
        Ready(PathBuf),
        NotFound,
        Quarantined(&'static str),
        IntegrityFailed(&'static str),
    }
    let resolved = crate::spawn_blocking(move || {
        let manifest = load_desktop_dist_manifest(&dist_dir);
        let Some(entry) = manifest
            .get("artifacts")
            .and_then(Value::as_object)
            .and_then(|a| a.get(&fname))
            .filter(|v| !v.is_null())
        else {
            return DownloadResolution::NotFound;
        };
        match distribution::validate_manifest_artifact(&dist_dir, &fname, entry) {
            Ok(validated) => DownloadResolution::Ready(validated.path),
            Err(rej) if rej.legacy => DownloadResolution::Quarantined(rej.code),
            Err(rej) if rej.code == "missing_file" => DownloadResolution::NotFound,
            Err(rej) => DownloadResolution::IntegrityFailed(rej.code),
        }
    })
    .await
    .unwrap_or(DownloadResolution::NotFound);

    let file_path = match resolved {
        DownloadResolution::Ready(target) => target,
        DownloadResolution::NotFound => {
            return v4_not_found(method, "not_found", path, request_id);
        }
        DownloadResolution::Quarantined(code) => {
            return v4_problem_with_code(
                method,
                StatusCode::GONE,
                "legacy_artifact_quarantined",
                &format!(
                    "Artifact '{filename}' was blocked ({code}): legacy pre-Rust or unattested installers are no longer served. Use an attested native Rust desktop bundle instead."
                ),
                path,
                request_id,
            );
        }
        DownloadResolution::IntegrityFailed(code) => {
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "artifact_integrity_failed",
                &format!("Artifact '{filename}' failed integrity verification ({code})."),
                path,
                request_id,
            );
        }
    };
    let mime = crate::routes::guess_mime_type(filename);
    let extra = vec![(
        http::header::CONTENT_DISPOSITION,
        crate::routes::attachment_content_disposition(filename),
    )];
    serve_conditional_file(
        method,
        headers,
        &file_path,
        mime,
        "private, no-cache",
        &extra,
        "not_found",
        path,
        request_id,
    )
    .await
}

pub(super) fn detect_visitor_os(ua: &str) -> &'static str {
    let lower = ua.to_ascii_lowercase();
    if lower.is_empty() {
        return "";
    }
    if lower.contains("android")
        || lower.contains("iphone")
        || lower.contains("ipad")
        || lower.contains("ipod")
    {
        return "";
    }
    if lower.contains("windows") {
        return "windows";
    }
    if lower.contains("mac os x") || lower.contains("macintosh") {
        return "macos";
    }
    if lower.contains("linux") || lower.contains("x11") {
        return "linux";
    }
    ""
}

pub(super) fn server_bind_class() -> &'static str {
    let raw = std::env::var("_TOFU_RUNTIME_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("BIND_HOST").ok())
        .unwrap_or_else(|| "0.0.0.0".to_owned());
    let host = raw.trim().to_ascii_lowercase();
    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        "loopback"
    } else if matches!(host.as_str(), "" | "0.0.0.0" | "::") {
        "all"
    } else {
        "specific"
    }
}

pub(super) fn host_reachability(host_header: &str) -> &'static str {
    let stripped = host_header.trim();
    let h = if let Some(rest) = stripped.strip_prefix('[') {
        rest.split(']')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    } else {
        stripped
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    };
    if matches!(h.as_str(), "" | "localhost" | "localhost.localdomain") {
        return "loopback";
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        if tofu_contracts::net::is_loopback_or_mapped(ip) {
            return "loopback";
        }
        match ip {
            std::net::IpAddr::V4(v4) if v4.is_private() || v4.is_link_local() => {
                return "private";
            }
            std::net::IpAddr::V6(v6) if (v6.segments()[0] & 0xfe00) == 0xfc00 => {
                return "private";
            }
            _ => return "public",
        }
    }
    "public"
}

pub(super) fn desktop_download_url() -> String {
    let repo = std::env::var("TOFU_UPDATE_REPO")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rangehow/ToFu".to_owned());
    format!("https://github.com/{repo}/releases/latest")
}

fn read_version_file(path: &Path) -> String {
    read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0.0.0-dev".to_owned())
}

fn read_server_version(project_root: &Path, fallback_root: &Path) -> String {
    let primary = project_root.join("VERSION");
    if let Some(version) = read_regular_nofollow_to_string_bounded(&primary, MAX_FRAME_BODY_BYTES)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return version;
    }
    if fallback_root != project_root {
        return read_version_file(&fallback_root.join("VERSION"));
    }
    "0.0.0-dev".to_owned()
}

pub(super) struct DesktopPresence {
    pub(super) nodes: Vec<Value>,
    pub(super) agents: Vec<Value>,
    pub(super) credentials: Vec<Map<String, Value>>,
    pub(super) pending_commands: usize,
    pub(super) observed_at: f64,
    pub(super) server_version: String,
}

fn is_version_outdated(node_version: Option<&str>, server_semver: Option<(u64, u64, u64)>) -> bool {
    node_version
        .and_then(parse_semver)
        .zip(server_semver)
        .is_some_and(|(node_v, srv_v)| node_v < srv_v)
}

pub(super) async fn read_desktop_presence(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
) -> Result<DesktopPresence, RouteStorageError> {
    let credentials = list_bridge_credentials(routes, owner, tenant).await?;
    let credential_rows = credentials
        .iter()
        .filter_map(|credential| {
            let id = credential.get("id")?.as_str()?;
            Some((
                id,
                json!({
                    "id": id,
                    "name": credential.get("name"),
                    "created_at": credential.get("created_at"),
                }),
            ))
        })
        .collect::<HashMap<_, _>>();
    let records = list_node_records(routes, owner).await?;
    // The retained node record is owner-keyed. Its current bridge credential
    // is the tenant boundary, including for offline and pending nodes.
    let records = records
        .iter()
        .filter(|record| {
            record["credentialId"]
                .as_str()
                .is_some_and(|id| credential_rows.contains_key(id))
        })
        .collect::<Vec<_>>();
    let project_root = routes.project_root();
    let fallback_root = crate::routes::site_packs::repo_root_dir(routes);
    let server_version =
        crate::spawn_blocking(move || read_server_version(&project_root, &fallback_root))
            .await
            .unwrap_or_else(|_| "0.0.0-dev".to_owned());
    let server_semver = parse_semver(&server_version);
    let observed_at = now_seconds();
    let owner_scope = dispatch::CommandBinding::owner_scope(owner, tenant);
    let engine = &routes.desktop_commands.engine;
    let mut by_binding = engine
        .list_agents_with_wire_id(observed_at, Some(&owner_scope))
        .into_iter()
        .filter_map(|(wire_id, agent)| {
            Some((agent["agent_id"].as_str()?.to_owned(), (wire_id, agent)))
        })
        .collect::<HashMap<_, _>>();

    let mut live_by_node = HashMap::new();
    let mut bindings = HashSet::new();
    for record in &records {
        if record["state"] != "active"
            || record
                .get("conflict")
                .is_some_and(|conflict| !conflict.is_null())
        {
            continue;
        }
        let (Some(node), Some(credential)) =
            (record["nodeId"].as_str(), record["credentialId"].as_str())
        else {
            continue;
        };
        let binding = dispatch::CommandBinding::new(owner, tenant, node, credential);
        if let Some((_, mut agent)) = by_binding
            .remove(&binding.agent_key)
            .filter(|(_, agent)| agent["key_id"] == credential)
        {
            agent["agent_id"] = json!(node);
            agent["user_id"] = json!(owner.to_string());
            live_by_node.insert(node, agent);
        }
        bindings.insert(binding.agent_key);
    }
    let by_id = records
        .iter()
        .filter_map(|record| Some((record["nodeId"].as_str()?, *record)))
        .collect::<HashMap<_, _>>();
    let mut bound_credentials = HashSet::new();
    let mut nodes = Vec::with_capacity(records.len());
    let mut agents = Vec::new();
    for record in records {
        let (Some(node), Some(credential)) =
            (record["nodeId"].as_str(), record["credentialId"].as_str())
        else {
            continue;
        };
        bound_credentials.insert(credential);
        if let Some(replacement) = record
            .get("replacement")
            .and_then(|replacement| replacement["credentialId"].as_str())
        {
            bound_credentials.insert(replacement);
        }
        let predecessor = record
            .get("predecessor")
            .and_then(Value::as_str)
            .and_then(|id| {
                by_id.get(id).map(|record| {
                    json!({"node_id":id,"name":record.get("name"),
                    "online":live_by_node.get(id).is_some_and(|agent| agent["online"] == true)})
                })
            });
        let mut row = node_row_from_record(record, credential_rows.get(credential), predecessor);
        if let Some(agent) = live_by_node.get(node) {
            for field in [
                "online",
                "last_seen",
                "version",
                "system",
                "share_roots",
                "route",
            ] {
                row[field] = agent[field].clone();
            }
            if agent["platform"]
                .as_str()
                .is_some_and(|platform| !platform.is_empty())
            {
                row["platform"] = agent["platform"].clone();
            }
            let online = agent["online"] == true;
            row["tiers"] = if online {
                tiers_from_capabilities(agent.get("capabilities").and_then(Value::as_object))
            } else {
                read_only_tiers()
            };
            row["rtt_ms"] = if online {
                agent
                    .get("rtt_ms")
                    .and_then(Value::as_u64)
                    .map(Value::from)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            row["running"] = json!(if online {
                agent.get("running").and_then(Value::as_u64).unwrap_or(0)
            } else {
                0
            });
            row["outdated"] = json!(is_version_outdated(
                agent["version"].as_str(),
                server_semver
            ));
            agents.push(agent.clone());
        }
        nodes.push(row);
    }

    // Surface live in-process desktop agents (the packaged app's own local node)
    // alongside paired registry nodes so UI/policy callers see them immediately.
    let mut process_agents: Vec<(String, String, Value)> = by_binding
        .into_iter()
        .filter_map(|(agent_key, (wire_id, agent))| {
            if agent["key_id"].as_str() != Some(PROCESS_AGENT_KEY_ID) || agent["online"] != true {
                return None;
            }
            let node_id = wire_id.filter(|id| !id.is_empty())?;
            let expected =
                dispatch::CommandBinding::new(owner, tenant, &node_id, PROCESS_AGENT_KEY_ID);
            (expected.agent_key == agent_key).then_some((node_id, agent_key, agent))
        })
        .collect();
    process_agents.sort_by(|a, b| a.0.cmp(&b.0));
    for (node_id, agent_key, mut agent) in process_agents {
        agent["agent_id"] = json!(node_id);
        agent["user_id"] = json!(owner.to_string());
        let name = agent
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(node_id.as_str())
            .to_owned();
        let platform = agent
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let version = agent
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let outdated = is_version_outdated(Some(version.as_str()), server_semver);
        let tiers = tiers_from_capabilities(agent.get("capabilities").and_then(Value::as_object));
        let rtt_ms = agent
            .get("rtt_ms")
            .and_then(Value::as_u64)
            .map(Value::from)
            .unwrap_or(Value::Null);
        let running = agent.get("running").and_then(Value::as_u64).unwrap_or(0);
        let share_roots = agent
            .get("share_roots")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        nodes.push(json!({
            "node_id": node_id,
            "name": name,
            "state": "active",
            "online": true,
            "last_seen": agent.get("last_seen").cloned().unwrap_or(Value::Null),
            "platform": platform,
            "version": version,
            "outdated": outdated,
            "system": agent.get("system").cloned().unwrap_or(Value::Null),
            "share_roots": share_roots,
            "tiers": tiers,
            "credential": Value::Null,
            "attachment": "process",
            "fingerprint": Value::Null,
            "kind": "computer",
            "paired_at": Value::Null,
            "confirmed_at": Value::Null,
            "route": agent.get("route").cloned().unwrap_or(Value::Null),
            "rtt_ms": rtt_ms,
            "running": running,
            "replacement_fingerprint": Value::Null,
            "conflict": Value::Null,
            "predecessor": Value::Null,
        }));
        agents.push(agent);
        bindings.insert(agent_key);
    }

    for credential in &credentials {
        let Some(id) = credential.get("id").and_then(Value::as_str) else {
            continue;
        };
        if bound_credentials.insert(id) {
            nodes.push(node_row_from_unbound_credential(&credential_rows[id]));
        }
    }

    Ok(DesktopPresence {
        nodes,
        agents,
        credentials,
        pending_commands: engine.pending_commands_for_agents(&owner_scope, &bindings),
        observed_at,
        server_version,
    })
}

pub(super) async fn handle_desktop_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let ua = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let visitor_os = detect_visitor_os(ua);
    let requested_os = query_param(query, "os").unwrap_or_default();
    let target_os = match requested_os.as_str() {
        "" => visitor_os,
        "windows" => "windows",
        "macos" => "macos",
        "linux" => "linux",
        "all" => "all",
        _ => {
            return Some(v4_bad_request(
                method,
                "os must be windows, macos, linux or all",
                path,
                request_id,
            ))
        }
    };
    let arch_query = query_param(query, "arch").unwrap_or_default();
    let arch_hint = if arch_query.trim().is_empty() {
        headers
            .get("sec-ch-ua-arch")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    } else {
        &arch_query
    };
    // When choosing another machine, the browser's CPU is not a filter.
    let target_arch = if requested_os.is_empty() {
        distribution::visitor_arch(ua, arch_hint)
    } else {
        distribution::visitor_arch("", &arch_query)
    };

    let tenant_id = tenant_id_str(principal);
    if let Err(error) = read_device_policy(routes, owner).await {
        return Some(v4_storage_problem(method, &error, path, request_id, false));
    }
    let presence = match read_desktop_presence(routes, owner, &tenant_id).await {
        Ok(presence) => presence,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let connected = presence.agents.iter().any(|agent| agent["online"] == true);
    let last_poll = presence
        .agents
        .iter()
        .filter_map(|agent| agent["last_seen"].as_f64())
        .reduce(f64::max);
    let seconds_ago =
        last_poll.map(|last| ((presence.observed_at - last).max(0.0) * 10.0).round() / 10.0);

    let host = headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    let server_url = format!("{scheme}://{host}");
    let reachability = host_reachability(host);
    let server_version = presence.server_version;
    let dist_dir = desktop_dist_dir(routes);
    let download_base = server_url.clone();
    let download_version = server_version.clone();
    let inspection = crate::spawn_blocking(move || {
        distribution::inspect_downloads(
            &dist_dir,
            target_os,
            target_arch,
            &download_base,
            &download_version,
        )
    })
    .await
    .unwrap_or(distribution::DownloadsInspection {
        downloads: Vec::new(),
        rejected_downloads: Vec::new(),
        distribution_status: "unavailable",
    });

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "connected": connected,
            "last_poll": last_poll.unwrap_or(0.0),
            "visitor_os": visitor_os,
            "secondsAgo": seconds_ago,
            "pending_commands": presence.pending_commands,
            "agents": presence.agents,
            "nodes": presence.nodes,
            "setup_state": if connected { "connected" } else { "pair" },
            "download_url": desktop_download_url(),
            "downloads": inspection.downloads,
            "rejected_downloads": inspection.rejected_downloads,
            "distribution_status": inspection.distribution_status,
            "server_version": server_version,
            "installers_refreshing": false,
            "server_url": server_url,
            "server_url_reachability": reachability,
            "bridge_tokens_issued": presence.credentials.len(),
            "server_bind": server_bind_class(),
        }),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn builder_unavailable_problem_is_501_with_truthful_extensions() {
        for (os, expected_fmt) in [("windows", "exe"), ("linux", "tar.gz")] {
            let resp = desktop_builder_unavailable_problem(
                &Method::POST,
                os,
                "full",
                "/api/v4/desktop/build",
                "req-desktop-build",
            );
            assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
            assert_eq!(
                resp.headers()
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/problem+json")
            );
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "desktop_builder_unavailable");
            assert_eq!(body["status"], 501);
            assert_eq!(body["requestId"], "req-desktop-build");
            assert_eq!(body["os"], os);
            assert_eq!(body["kind"], "full");
            assert_eq!(body["state"], "unavailable");
            assert_eq!(body["execution_mode"], "external_workflow");
            assert_eq!(body["in_process_builder"], false);
            assert_eq!(body["runtime_kind"], "rust-native");
            assert_eq!(body["expected_format"], expected_fmt);
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .contains(".github/workflows/desktop.yml"));
            assert!(!body["detail"]
                .as_str()
                .unwrap()
                .contains("records the build request"));
        }
    }

    #[test]
    fn enrich_build_descriptor_preserves_idle_and_adds_external_metadata() {
        let enriched = enrich_build_descriptor(json!({"state": "idle"}), "windows");
        assert_eq!(enriched["state"], "idle");
        assert_eq!(enriched["execution_mode"], "external_workflow");
        assert_eq!(enriched["in_process_builder"], false);
        assert_eq!(enriched["expected_format"], "exe");
        assert!(enriched.get("note").is_none());
    }

    #[test]
    fn host_reachability_classifies_ipv4_mapped_ipv6_loopback_as_loopback() {
        assert_eq!(host_reachability("[::ffff:127.0.0.1]"), "loopback");
        assert_eq!(host_reachability("[::ffff:127.0.0.1]:15000"), "loopback");
        assert_eq!(host_reachability("[::FFFF:127.0.0.2]:443"), "loopback");
        assert_eq!(host_reachability("127.0.0.1:15000"), "loopback");
        assert_eq!(host_reachability("[::1]:15000"), "loopback");
        assert_eq!(host_reachability("93.184.216.34"), "public");
    }

    #[test]
    fn load_desktop_dist_manifest_rejects_symlink_and_oversized_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let valid_payload = r#"{"artifacts":{"Tofu-1.0.0-linux-x86_64.tar.gz":{}}}"#;

        #[cfg(unix)]
        {
            let target = dir.path().join("real-manifest.json");
            fs::write(&target, valid_payload).unwrap();
            std::os::unix::fs::symlink(&target, &manifest_path).unwrap();
            assert!(load_desktop_dist_manifest(dir.path()).is_empty());
            fs::remove_file(&manifest_path).unwrap();

            // Dangling manifest symlink must stay closed and not load sidecars.
            std::os::unix::fs::symlink(dir.path().join("missing.json"), &manifest_path).unwrap();
            assert!(load_desktop_dist_manifest(dir.path()).is_empty());
            fs::remove_file(&manifest_path).unwrap();
        }

        let mut oversized = " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES);
        oversized.push_str(valid_payload);
        fs::write(&manifest_path, oversized).unwrap();
        assert!(load_desktop_dist_manifest(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn desktop_release_version_reads_are_bounded_and_nofollow() {
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join("VERSION");
        fs::write(&version, " 1.2.3\n").unwrap();
        assert_eq!(read_version_file(&version), "1.2.3");

        let target = dir.path().join("real-version");
        fs::write(&target, "9.9.9\n").unwrap();
        fs::remove_file(&version).unwrap();
        std::os::unix::fs::symlink(&target, &version).unwrap();
        assert_eq!(read_version_file(&version), "0.0.0-dev");
        fs::remove_file(&version).unwrap();

        let mut oversized = "9.9.9\n".to_owned();
        oversized.push_str(&" ".repeat(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1 - oversized.len(),
        ));
        fs::write(&version, oversized).unwrap();
        assert_eq!(read_version_file(&version), "0.0.0-dev");
        fs::remove_file(&version).unwrap();

        crate::test_fs_helpers::make_fifo(&version);
        let fifo = version.clone();
        let fifo_for_read = version.clone();
        let got = crate::test_fs_helpers::run_sync_no_fifo_block(
            &fifo,
            false,
            "desktop release VERSION FIFO",
            move || read_version_file(&fifo_for_read),
        );
        assert_eq!(got, "0.0.0-dev");
    }
}
