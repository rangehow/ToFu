#![forbid(unsafe_code)]
//! Pure-Rust Helm rendered release security and topology contract validator.

use crate::error::{RpcError, RpcResult};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

const PROCESS_ROLES: [&str; 3] = ["api", "worker", "scheduler"];
const POSTGRES_DSN_FILE: &str = "/run/secrets/tofu/postgres-dsn";

const FORBIDDEN_ENVIRONMENT: [&str; 12] = [
    "TOFU_DB_BACKEND",
    "TOFU_POSTGRES_DSN",
    "TOFU_REDIS_URL",
    "TOFU_REPLICA_RING",
    "TOFU_REQUIRE_PG",
    "TOFU_STORAGE_MODE",
    "TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE",
    "TOFU_STORAGE_PARENT_PID",
    "TOFU_STORAGE_PROJECT_ROOT",
    "TOFU_STORAGE_TEST_BACKEND",
    "TOFU_STORAGE_TEST_POSTGRES_DSN_FILE",
    "TOFU_STORAGE_TOKEN",
];

const FIXED_ENVIRONMENT_VALUES: [(&str, &str); 6] = [
    ("MALLOC_ARENA_MAX", "8"),
    ("TOFU_DEPLOYMENT_MODE", "distributed"),
    ("TOFU_DISTRIBUTED_PREVIEW_MODE", "read-only"),
    ("TOFU_POSTGRES_DSN_FILE", POSTGRES_DSN_FILE),
    ("TOFU_REDIS_URL_FILE", "/run/secrets/tofu/redis-url"),
    (
        "TOFU_STORAGE_CONNECTION_FILE",
        "/run/tofu-storage/connection.json",
    ),
];

const APP_PROBE_PATHS: [(&str, &str); 3] = [
    ("startupProbe", "/health/startup"),
    ("readinessProbe", "/health/ready"),
    ("livenessProbe", "/health/live"),
];

const SIDECAR_COMMAND: &[&str] = &[
    "tofu-sql-authority",
    "serve",
    "--backend",
    "postgres",
    "--root",
    "/app",
];
const SIDECAR_PROBE_BINARY: &str = "/app/packages/tofu-server/target/release/tofu-server";
const SIDECAR_PROBE_COMMANDS: [(&str, &[&str]); 3] = [
    ("startupProbe", &[SIDECAR_PROBE_BINARY, "probe-storage"]),
    ("readinessProbe", &[SIDECAR_PROBE_BINARY, "probe-storage"]),
    (
        "livenessProbe",
        &[SIDECAR_PROBE_BINARY, "probe-storage", "--liveness"],
    ),
];

fn empty_map<'a>() -> &'a Map<String, Value> {
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    EMPTY.get_or_init(Map::new)
}

fn digest_image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[^@\s]+@sha256:[a-f0-9]{64}\z").expect("valid digest regex"))
}

fn require(condition: bool, message: impl Into<String>, errors: &mut Vec<String>) {
    if !condition {
        errors.push(message.into());
    }
}

fn mapping(value: Option<&Value>) -> &Map<String, Value> {
    value.and_then(Value::as_object).unwrap_or_else(empty_map)
}

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn command_matches(command: &[Value], expected: &[&str]) -> bool {
    command
        .iter()
        .map(Value::as_str)
        .eq(expected.iter().copied().map(Some))
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn py_str_opt(value: Option<&Value>) -> String {
    value.map_or_else(|| "None".to_string(), py_str)
}

fn is_int(value: Option<&Value>) -> bool {
    value.is_some_and(|v| v.is_i64() || v.is_u64())
}

fn environment<'a>(
    container: &'a Map<String, Value>,
) -> (HashMap<&'a str, &'a Map<String, Value>>, BTreeSet<String>) {
    let mut result: HashMap<&'a str, &'a Map<String, Value>> = HashMap::new();
    let mut duplicates: BTreeSet<String> = BTreeSet::new();
    for item in list(container.get("env")) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        if result.contains_key(name) {
            duplicates.insert(name.to_string());
        }
        result.insert(name, obj);
    }
    (result, duplicates)
}

fn container_security_is_rootless(container: &Map<String, Value>) -> bool {
    let security = mapping(container.get("securityContext"));
    let capabilities = mapping(security.get("capabilities"));
    let drop_is_all = capabilities
        .get("drop")
        .and_then(Value::as_array)
        .is_some_and(|items| items.len() == 1 && items[0].as_str() == Some("ALL"));
    security.get("allowPrivilegeEscalation") == Some(&Value::Bool(false))
        && security.get("readOnlyRootFilesystem") == Some(&Value::Bool(true))
        && security.get("runAsNonRoot") == Some(&Value::Bool(true))
        && security.get("runAsUser").and_then(Value::as_i64) == Some(10001)
        && security.get("runAsGroup").and_then(Value::as_i64) == Some(10001)
        && drop_is_all
        && mapping(security.get("seccompProfile"))
            .get("type")
            .and_then(Value::as_str)
            == Some("RuntimeDefault")
        && security.get("privileged") != Some(&Value::Bool(true))
}

fn pod_spec_for_document(document: &Map<String, Value>) -> Option<(String, &Map<String, Value>)> {
    let kind_val = document.get("kind");
    let kind = kind_val.and_then(Value::as_str)?;
    let metadata = mapping(document.get("metadata"));
    let name_str = metadata
        .get("name")
        .map_or_else(|| "<unnamed>".to_string(), py_str);
    let identity = format!("{kind}/{name_str}");
    let spec = mapping(document.get("spec"));
    match kind {
        "Deployment" | "Job" => {
            Some((identity, mapping(mapping(spec.get("template")).get("spec"))))
        }
        "CronJob" => {
            let job = mapping(mapping(spec.get("jobTemplate")).get("spec"));
            Some((identity, mapping(mapping(job.get("template")).get("spec"))))
        }
        _ => None,
    }
}

fn postgres_job_command(document: &Map<String, Value>, action: &str) -> bool {
    pod_spec_for_document(document).is_some_and(|(_, pod)| {
        let containers = list(pod.get("containers"));
        matches!(containers, [container] if command_matches(
            list(container.get("command")),
            &["tofu-sql-authority", action, "--dsn-file", POSTGRES_DSN_FILE],
        ))
    })
}

fn validate_deployment(role: &str, deployment: &Map<String, Value>, errors: &mut Vec<String>) {
    let meta_name = py_str_opt(mapping(deployment.get("metadata")).get("name"));
    let identity = format!("Deployment/{meta_name}");
    let deployment_spec = mapping(deployment.get("spec"));
    require(
        deployment_spec.get("replicas").and_then(Value::as_i64) == Some(1),
        format!("{identity} must default to one replica until durable execution cutover"),
        errors,
    );

    let template = mapping(deployment_spec.get("template"));
    let pod_spec = mapping(template.get("spec"));
    let selector = mapping(mapping(deployment_spec.get("selector")).get("matchLabels"));
    let labels = mapping(mapping(template.get("metadata")).get("labels"));
    let selector_matches = selector
        .iter()
        .all(|(k, v)| labels.get(k).unwrap_or(&Value::Null) == v);
    require(
        selector_matches,
        format!("{identity} selector does not match its Pod labels"),
        errors,
    );

    let mut containers: HashMap<&str, &Map<String, Value>> = HashMap::new();
    for item in list(pod_spec.get("containers")) {
        if let Some(obj) = item.as_object() {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                containers.insert(name, obj);
            }
        }
    }
    let actual_names: BTreeSet<&str> = containers.keys().copied().collect();
    let expected_names: BTreeSet<&str> = BTreeSet::from([role, "storage-sidecar"]);
    require(
        actual_names == expected_names,
        format!("{identity} must contain exactly app and storage-sidecar containers"),
        errors,
    );

    let app = containers.get(role).copied().unwrap_or_else(empty_map);
    let sidecar = containers
        .get("storage-sidecar")
        .copied()
        .unwrap_or_else(empty_map);
    let (app_env, app_dups) = environment(app);
    let (sidecar_env, sidecar_dups) = environment(sidecar);

    for (label, env, duplicates) in [
        ("app", &app_env, &app_dups),
        ("sidecar", &sidecar_env, &sidecar_dups),
    ] {
        require(
            duplicates.is_empty(),
            format!(
                "{identity} {label} contains duplicate environment names: {}",
                duplicates.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
            errors,
        );
        let env_val = |key: &str| env.get(key).and_then(|entry| entry.get("value"));
        require(
            env_val("TOFU_DEPLOYMENT_MODE").and_then(Value::as_str) == Some("distributed"),
            format!("{identity} {label} must select distributed mode"),
            errors,
        );
        require(
            env_val("TOFU_PROCESS_ROLE").and_then(Value::as_str) == Some(role),
            format!("{identity} {label} process role mismatch"),
            errors,
        );
        let replica_source = mapping(
            env.get("TOFU_REPLICA_ID")
                .and_then(|entry| entry.get("valueFrom")),
        );
        require(
            mapping(replica_source.get("fieldRef"))
                .get("fieldPath")
                .and_then(Value::as_str)
                == Some("metadata.uid"),
            format!("{identity} {label} replica ID must use the immutable Pod UID"),
            errors,
        );
        let has_forbidden = FORBIDDEN_ENVIRONMENT.iter().any(|k| env.contains_key(*k));
        require(
            !has_forbidden,
            format!(
                "{identity} {label} exposes a removed, plaintext-secret, or \
                 test-authority configuration key"
            ),
            errors,
        );
        for (name, expected_value) in FIXED_ENVIRONMENT_VALUES {
            require(
                env_val(name).and_then(Value::as_str) == Some(expected_value),
                format!("{identity} {label} must keep chart-owned {name}"),
                errors,
            );
        }
    }

    for (probe_name, path) in APP_PROBE_PATHS {
        let probe = mapping(app.get(probe_name));
        require(
            mapping(probe.get("httpGet"))
                .get("path")
                .and_then(Value::as_str)
                == Some(path),
            format!("{identity} {probe_name} must use {path}"),
            errors,
        );
    }

    require(
        command_matches(list(sidecar.get("command")), SIDECAR_COMMAND),
        format!("{identity} sidecar must start the native PostgreSQL authority"),
        errors,
    );
    for (probe_name, expected_cmd) in SIDECAR_PROBE_COMMANDS {
        let command = list(mapping(mapping(sidecar.get(probe_name)).get("exec")).get("command"));
        require(
            command_matches(command, expected_cmd),
            format!("{identity} sidecar {probe_name} has the wrong dependency boundary"),
            errors,
        );
    }

    let mut volumes: HashMap<&str, &Map<String, Value>> = HashMap::new();
    for item in list(pod_spec.get("volumes")) {
        if let Some(obj) = item.as_object() {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                volumes.insert(name, obj);
            }
        }
    }
    let connection_volume = volumes
        .get("storage-connection")
        .copied()
        .unwrap_or_else(empty_map);
    require(
        mapping(connection_volume.get("emptyDir"))
            .get("medium")
            .and_then(Value::as_str)
            == Some("Memory"),
        format!("{identity} storage handoff must use a memory emptyDir"),
        errors,
    );
    let secret = mapping(
        volumes
            .get("external-services")
            .and_then(|vol| vol.get("secret")),
    );
    require(
        secret.get("defaultMode").and_then(Value::as_i64) == Some(0o400),
        format!("{identity} external secret files must be mode 0400"),
        errors,
    );
}

fn validate_pod_specs(documents: &[&Map<String, Value>], errors: &mut Vec<String>) {
    let digest_re = digest_image_re();
    for document in documents {
        let Some((identity, pod_spec)) = pod_spec_for_document(document) else {
            continue;
        };
        let pod_security = mapping(pod_spec.get("securityContext"));
        require(
            pod_spec.get("automountServiceAccountToken") == Some(&Value::Bool(false)),
            format!("{identity} must disable service-account token mounting"),
            errors,
        );
        require(
            pod_spec.get("hostNetwork") != Some(&Value::Bool(true)),
            format!("{identity} must not use the host network"),
            errors,
        );
        require(
            pod_security.get("runAsNonRoot") == Some(&Value::Bool(true))
                && pod_security.get("runAsUser").and_then(Value::as_i64) == Some(10001)
                && pod_security.get("runAsGroup").and_then(Value::as_i64) == Some(10001),
            format!("{identity} Pod security context is not rootless"),
            errors,
        );
        for volume in list(pod_spec.get("volumes")) {
            if let Some(obj) = volume.as_object() {
                require(
                    !obj.contains_key("hostPath"),
                    format!("{identity} must not use hostPath storage"),
                    errors,
                );
            }
        }
        for container in list(pod_spec.get("containers")) {
            let Some(obj) = container.as_object() else {
                continue;
            };
            let name = obj
                .get("name")
                .map_or_else(|| "<unnamed>".to_string(), py_str);
            let image = obj.get("image").map_or_else(String::new, py_str);
            require(
                digest_re.is_match(&image),
                format!("{identity} container {name} image is not digest-pinned"),
                errors,
            );
            require(
                container_security_is_rootless(obj),
                format!("{identity} container {name} security context is incomplete"),
                errors,
            );
        }
    }
}

pub fn validate_rendered_release(documents: &[Value]) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    let mut identities: HashSet<(String, String)> = HashSet::new();
    let mut by_kind: HashMap<String, Vec<&Map<String, Value>>> = HashMap::new();
    let mut doc_maps: Vec<&Map<String, Value>> = Vec::with_capacity(documents.len());

    for raw in documents {
        let document = raw.as_object().unwrap_or_else(empty_map);
        doc_maps.push(document);
        let kind_val = document.get("kind");
        let kind_str = kind_val.and_then(Value::as_str);
        let metadata = mapping(document.get("metadata"));
        let name_val = metadata.get("name");
        let name_str = name_val.and_then(Value::as_str);

        require(
            kind_str.is_some_and(|s| !s.is_empty()),
            "object missing kind",
            &mut errors,
        );
        require(
            name_str.is_some_and(|s| !s.is_empty()),
            format!("{} missing name", py_str_opt(kind_val)),
            &mut errors,
        );
        if let (Some(k), Some(n)) = (kind_str, name_str) {
            let identity = (k.to_string(), n.to_string());
            require(
                !identities.contains(&identity),
                format!("duplicate {k}/{n}"),
                &mut errors,
            );
            identities.insert(identity);
            by_kind.entry(k.to_string()).or_default().push(document);
        }
    }

    require(
        by_kind.get("Secret").is_none_or(Vec::is_empty),
        "chart must not render credential Secrets",
        &mut errors,
    );

    let mut deployments: IndexMap<String, &Map<String, Value>> = IndexMap::new();
    for deployment in by_kind.get("Deployment").map_or(&[][..], Vec::as_slice) {
        let template = mapping(mapping(deployment.get("spec")).get("template"));
        let labels = mapping(mapping(template.get("metadata")).get("labels"));
        let role_val = labels.get("tofu.openai.com/process-role");
        let role_str = role_val.and_then(Value::as_str);
        require(
            role_str.is_some_and(|r| PROCESS_ROLES.contains(&r)),
            "Deployment has invalid process role",
            &mut errors,
        );
        if let Some(role) = role_str {
            require(
                !deployments.contains_key(role),
                format!("duplicate {role} Deployment"),
                &mut errors,
            );
            deployments.insert(role.to_string(), deployment);
        }
    }
    require(
        deployments.len() == PROCESS_ROLES.len()
            && PROCESS_ROLES.iter().all(|r| deployments.contains_key(*r)),
        "default release must render api, worker, and scheduler Deployments",
        &mut errors,
    );

    for (role, deployment) in &deployments {
        validate_deployment(role, deployment, &mut errors);
    }

    validate_pod_specs(&doc_maps, &mut errors);

    let services = by_kind.get("Service").map_or(&[][..], Vec::as_slice);
    require(
        services.len() == 1,
        "default release must render one API Service",
        &mut errors,
    );
    if services.len() == 1 {
        let service_spec = mapping(services[0].get("spec"));
        let selector = mapping(service_spec.get("selector"));
        require(
            selector
                .get("tofu.openai.com/process-role")
                .and_then(Value::as_str)
                == Some("api"),
            "Service must select only API Pods",
            &mut errors,
        );
        let session_affinity = service_spec.get("sessionAffinity");
        require(
            session_affinity.is_none()
                || session_affinity == Some(&Value::Null)
                || session_affinity.and_then(Value::as_str) == Some("None"),
            "Service must not require sticky sessions",
            &mut errors,
        );
    }

    let jobs = by_kind.get("Job").map_or(&[][..], Vec::as_slice);
    require(
        jobs.len() == 1,
        "default release must render one migration Job",
        &mut errors,
    );
    if jobs.len() == 1 {
        let metadata = mapping(jobs[0].get("metadata"));
        let annotations = mapping(metadata.get("annotations"));
        require(
            annotations.get("helm.sh/hook").and_then(Value::as_str)
                == Some("pre-install,pre-upgrade"),
            "migration Job must run before install and upgrade",
            &mut errors,
        );
        require(
            is_int(mapping(jobs[0].get("spec")).get("activeDeadlineSeconds")),
            "migration Job requires a hard deadline",
            &mut errors,
        );
        require(
            postgres_job_command(jobs[0], "pg-migrate"),
            "migration Job must use the mounted PostgreSQL DSN file",
            &mut errors,
        );
    }

    let cronjobs = by_kind.get("CronJob").map_or(&[][..], Vec::as_slice);
    require(
        cronjobs.len() == 1,
        "default release must render one maintenance CronJob",
        &mut errors,
    );
    if cronjobs.len() == 1 {
        let cron_spec = mapping(cronjobs[0].get("spec"));
        let job_spec = mapping(mapping(cron_spec.get("jobTemplate")).get("spec"));
        require(
            cron_spec.get("concurrencyPolicy").and_then(Value::as_str) == Some("Forbid"),
            "maintenance CronJob must forbid overlap",
            &mut errors,
        );
        require(
            is_int(job_spec.get("activeDeadlineSeconds")),
            "maintenance CronJob requires a hard deadline",
            &mut errors,
        );
        require(
            postgres_job_command(cronjobs[0], "pg-integrity-check"),
            "maintenance CronJob must check the configured PostgreSQL authority",
            &mut errors,
        );
    }

    let policies = by_kind.get("NetworkPolicy").map_or(&[][..], Vec::as_slice);
    require(
        policies.len() >= 2,
        "release requires default-deny and API ingress policies",
        &mut errors,
    );
    let api_ingress_policies: Vec<&Map<String, Value>> = policies
        .iter()
        .copied()
        .filter(|policy| {
            mapping(policy.get("metadata"))
                .get("name")
                .map_or_else(String::new, py_str)
                .ends_with("-api-ingress")
        })
        .collect();
    require(
        api_ingress_policies.len() == 1,
        "release requires exactly one API ingress policy",
        &mut errors,
    );
    if api_ingress_policies.len() == 1 {
        let ingress_rules = list(mapping(api_ingress_policies[0].get("spec")).get("ingress"));
        let mut peers: Vec<&Map<String, Value>> = Vec::new();
        for rule in ingress_rules {
            for peer in list(mapping(Some(rule)).get("from")) {
                if let Some(obj) = peer.as_object() {
                    peers.push(obj);
                }
            }
        }
        require(
            peers.len() == 1,
            "API ingress policy requires exactly one bounded peer",
            &mut errors,
        );
        if peers.len() == 1 {
            let peer = peers[0];
            require(
                peer.get("podSelector").is_some_and(Value::is_object),
                "API ingress peer requires a podSelector",
                &mut errors,
            );
            if peer.contains_key("namespaceSelector") {
                require(
                    !mapping(peer.get("namespaceSelector")).is_empty(),
                    "API ingress must not use an empty namespaceSelector",
                    &mut errors,
                );
            }
        }
    }

    let hpas = by_kind
        .get("HorizontalPodAutoscaler")
        .map_or(&[][..], Vec::as_slice);
    require(
        hpas.is_empty(),
        "default release must not render HorizontalPodAutoscalers until \
         durable execution cutover",
        &mut errors,
    );

    errors.into_iter().filter(|e| !e.is_empty()).collect()
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "validate_rendered_release" => {
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("documents must be an array"))?;
            let errors = validate_rendered_release(docs);
            Ok(Value::Array(
                errors.into_iter().map(Value::String).collect(),
            ))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.check_helm_render op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal_deployment(role: &str, replicas: i64) -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": format!("tofu-{role}")},
            "spec": {
                "replicas": replicas,
                "template": {
                    "metadata": {
                        "labels": {"tofu.openai.com/process-role": role}
                    },
                    "spec": {}
                }
            }
        })
    }

    fn full_env(role: &str) -> Value {
        json!([
            {"name": "MALLOC_ARENA_MAX", "value": "8"},
            {"name": "TOFU_DEPLOYMENT_MODE", "value": "distributed"},
            {"name": "TOFU_DISTRIBUTED_PREVIEW_MODE", "value": "read-only"},
            {"name": "TOFU_POSTGRES_DSN_FILE", "value": "/run/secrets/tofu/postgres-dsn"},
            {"name": "TOFU_REDIS_URL_FILE", "value": "/run/secrets/tofu/redis-url"},
            {"name": "TOFU_STORAGE_CONNECTION_FILE", "value": "/run/tofu-storage/connection.json"},
            {"name": "TOFU_PROCESS_ROLE", "value": role},
            {"name": "TOFU_REPLICA_ID", "valueFrom": {"fieldRef": {"fieldPath": "metadata.uid"}}}
        ])
    }

    fn rootless_sec() -> Value {
        json!({
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "runAsNonRoot": true,
            "runAsUser": 10001,
            "runAsGroup": 10001,
            "capabilities": {"drop": ["ALL"]},
            "seccompProfile": {"type": "RuntimeDefault"}
        })
    }

    fn valid_release() -> Vec<Value> {
        let img = format!("ghcr.io/rangehow/tofu@sha256:{}", "a".repeat(64));
        let mut docs: Vec<Value> = PROCESS_ROLES
            .iter()
            .map(|role| {
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": {"name": format!("tofu-{role}")},
                    "spec": {
                        "replicas": 1,
                        "selector": {"matchLabels": {"tofu.openai.com/process-role": role}},
                        "template": {
                            "metadata": {"labels": {"tofu.openai.com/process-role": role}},
                            "spec": {
                                "automountServiceAccountToken": false,
                                "securityContext": {"runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001},
                                "volumes": [
                                    {"name": "storage-connection", "emptyDir": {"medium": "Memory"}},
                                    {"name": "external-services", "secret": {"defaultMode": 0o400}}
                                ],
                                "containers": [
                                    {
                                        "name": role,
                                        "image": img,
                                        "env": full_env(role),
                                        "securityContext": rootless_sec(),
                                        "startupProbe": {"httpGet": {"path": "/health/startup"}},
                                        "readinessProbe": {"httpGet": {"path": "/health/ready"}},
                                        "livenessProbe": {"httpGet": {"path": "/health/live"}}
                                    },
                                    {
                                        "name": "storage-sidecar",
                                        "image": img,
                                        "command": ["tofu-sql-authority", "serve", "--backend", "postgres", "--root", "/app"],
                                        "env": full_env(role),
                                        "securityContext": rootless_sec(),
                                        "startupProbe": {"exec": {"command": ["/app/packages/tofu-server/target/release/tofu-server", "probe-storage"]}},
                                        "readinessProbe": {"exec": {"command": ["/app/packages/tofu-server/target/release/tofu-server", "probe-storage"]}},
                                        "livenessProbe": {"exec": {"command": ["/app/packages/tofu-server/target/release/tofu-server", "probe-storage", "--liveness"]}}
                                    }
                                ]
                            }
                        }
                    }
                })
            })
            .collect();
        docs.push(json!({
            "kind": "Service",
            "metadata": {"name": "tofu-api"},
            "spec": {"selector": {"tofu.openai.com/process-role": "api"}}
        }));
        docs.push(json!({
            "kind": "Job",
            "metadata": {"name": "tofu-migrate", "annotations": {"helm.sh/hook": "pre-install,pre-upgrade"}},
            "spec": {
                "activeDeadlineSeconds": 300,
                "template": {"spec": {
                    "automountServiceAccountToken": false,
                    "securityContext": {"runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001},
                    "containers": [{"name": "migrate", "image": img, "securityContext": rootless_sec(),
                        "command": ["tofu-sql-authority", "pg-migrate", "--dsn-file", "/run/secrets/tofu/postgres-dsn"]}]
                }}
            }
        }));
        docs.push(json!({
            "kind": "CronJob",
            "metadata": {"name": "tofu-maint"},
            "spec": {
                "concurrencyPolicy": "Forbid",
                "jobTemplate": {"spec": {
                    "activeDeadlineSeconds": 300,
                    "template": {"spec": {
                        "automountServiceAccountToken": false,
                        "securityContext": {"runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001},
                        "containers": [{"name": "maint", "image": img, "securityContext": rootless_sec(),
                            "command": ["tofu-sql-authority", "pg-integrity-check", "--dsn-file", "/run/secrets/tofu/postgres-dsn"]}]
                    }}
                }}
            }
        }));
        docs.push(json!({
            "kind": "NetworkPolicy",
            "metadata": {"name": "tofu-default-deny"},
            "spec": {}
        }));
        docs.push(json!({
            "kind": "NetworkPolicy",
            "metadata": {"name": "tofu-api-ingress"},
            "spec": {"ingress": [{"from": [{"podSelector": {}}]}]}
        }));
        docs
    }

    #[test]
    fn valid_release_passes_with_zero_errors() {
        let errors = validate_rendered_release(&valid_release());
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[test]
    fn rejects_missing_migration_dsn_and_sqlite_maintenance() {
        let mut release = valid_release();
        let migration = release.iter_mut().find(|doc| doc["kind"] == "Job").unwrap();
        migration["spec"]["template"]["spec"]["containers"][0]["command"] =
            json!(["tofu-sql-authority", "pg-migrate"]);
        let maintenance = release
            .iter_mut()
            .find(|doc| doc["kind"] == "CronJob")
            .unwrap();
        maintenance["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0]
            ["command"] = json!(["tofu-sql-authority", "integrity-check", "--root", "/app"]);
        let errors = validate_rendered_release(&release);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("migration Job"), "{errors:?}");
        assert!(errors[1].contains("maintenance CronJob"), "{errors:?}");
    }

    #[test]
    fn rejects_offline_readiness_and_dependency_aware_liveness() {
        let mut release = valid_release();
        let sidecar = &mut release[0]["spec"]["template"]["spec"]["containers"][1];
        sidecar["readinessProbe"]["exec"]["command"] = json!(["tofu-sql-authority", "status"]);
        sidecar["livenessProbe"]["exec"]["command"] = json!([
            "/app/packages/tofu-server/target/release/tofu-server",
            "probe-storage"
        ]);
        let errors = validate_rendered_release(&release);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("readinessProbe"), "{errors:?}");
        assert!(errors[1].contains("livenessProbe"), "{errors:?}");
    }

    #[test]
    fn rejects_preview_scaling_and_hpa() {
        let scaled = vec![
            minimal_deployment("api", 2),
            minimal_deployment("worker", 1),
            minimal_deployment("scheduler", 1),
        ];
        let errors = validate_rendered_release(&scaled);
        assert!(errors
            .iter()
            .any(|e| e.contains("api must default to one replica")));

        let mut with_hpa = vec![
            minimal_deployment("api", 1),
            minimal_deployment("worker", 1),
            minimal_deployment("scheduler", 1),
            json!({"kind": "HorizontalPodAutoscaler", "metadata": {"name": "tofu-api"}, "spec": {}}),
        ];
        let hpa_errors = validate_rendered_release(&with_hpa);
        assert!(hpa_errors
            .iter()
            .any(|e| e.contains("HorizontalPodAutoscalers")));
        with_hpa.pop();
        let default_errors = validate_rendered_release(&with_hpa);
        assert!(!default_errors
            .iter()
            .any(|e| e.contains("HorizontalPodAutoscalers")));
    }

    #[test]
    fn rejects_duplicate_env_and_writable_rootfs_and_empty_ns_selector() {
        let mut dep = minimal_deployment("api", 1);
        dep["spec"]["template"]["spec"]["containers"] = json!([
            {
                "name": "api",
                "image": format!("ghcr.io/rangehow/tofu-api@sha256:{}", "a".repeat(64)),
                "env": [
                    {"name": "TOFU_PROCESS_ROLE", "value": "api"},
                    {"name": "TOFU_PROCESS_ROLE", "value": "all"}
                ],
                "securityContext": {
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": false,
                    "capabilities": {"drop": ["ALL"]},
                    "runAsNonRoot": true,
                    "runAsUser": 10001,
                    "runAsGroup": 10001,
                    "seccompProfile": {"type": "RuntimeDefault"}
                }
            },
            {"name": "storage-sidecar"}
        ]);
        let errs = validate_rendered_release(&[dep]);
        assert!(errs
            .iter()
            .any(|e| e.contains("app contains duplicate environment names: TOFU_PROCESS_ROLE")));
        assert!(errs
            .iter()
            .any(|e| e.contains("container api security context is incomplete")));

        let policy = json!({
            "kind": "NetworkPolicy",
            "metadata": {"name": "tofu-api-ingress"},
            "spec": {"ingress": [{"from": [{"namespaceSelector": {}, "podSelector": {}}]}]}
        });
        let p_errs = validate_rendered_release(&[policy]);
        assert!(p_errs.contains(&"API ingress must not use an empty namespaceSelector".to_string()));
    }

    #[test]
    fn dispatch_roundtrip_and_unknown_op() {
        let out = dispatch(
            "validate_rendered_release",
            &json!({"documents": valid_release()}),
        )
        .expect("dispatch ok");
        assert_eq!(out, json!([]));
        let err = dispatch("bogus", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
