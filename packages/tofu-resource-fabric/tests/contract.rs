//! Contract guard: the fixture and every decision/receipt shape this crate
//! emits must validate against `contracts/resource_fabric_v1.schema.json`,
//! `contracts/distributed_workspace_v1.schema.json` and
//! `contracts/service_resource_v1.schema.json`.
//!
//! The validator implements only the JSON Schema keywords these contracts use
//! (local and cross-file `$ref`, type, required, properties,
//! additionalProperties, items, enum, const, anyOf, not, pattern, minimum,
//! maximum, minLength, maxLength, minItems, uniqueItems). Adding another
//! keyword to a contract requires extending this guard, which is deliberate:
//! an unvalidated keyword would silently weaken the check.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tofu_resource_fabric::capability::capability;
use tofu_resource_fabric::domain::Inventory;
use tofu_resource_fabric::error::codes;
use tofu_resource_fabric::fixtures::fixture_inventory;
use tofu_resource_fabric::graph::{ExecutionPlan, PlanStep, StepStatus};
use tofu_resource_fabric::placement::{place, PlacementRequest, PlacementSignals};
use tofu_resource_fabric::policy::{OperationKind, PlacementMode, PlacementPolicy};
use tofu_resource_fabric::receipt::{decide, ExecutionOutcome, ExecutionReceipt};
use tofu_resource_fabric::service::ServiceEntry;
use tofu_resource_fabric::summary::resource_center;
use tofu_resource_fabric::versioning::{check_write, FileVersion, VersionAuthority};
use tofu_resource_fabric::{resolve, resolve_uri, ResourceId, WorkspaceId};

struct Validator {
    schemas: BTreeMap<String, Value>,
}

impl Validator {
    fn load(dir: &Path) -> Self {
        let mut schemas = BTreeMap::new();
        for name in [
            "resource_fabric_v1.schema.json",
            "distributed_workspace_v1.schema.json",
            "service_resource_v1.schema.json",
            "node_manifest_v1.schema.json",
            "resource_graph_v1.schema.json",
            "resource_capability_v1.schema.json",
            "network_observation_v1.schema.json",
            "network_service_export_v1.schema.json",
            "resource_supply_v1.schema.json",
        ] {
            let path = dir.join(name);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            let value: Value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("invalid JSON in {}: {error}", path.display()));
            schemas.insert(name.to_string(), value);
        }
        Self { schemas }
    }

    fn validate_root(&self, file: &str, value: &Value) -> Vec<String> {
        let schema = self.schemas.get(file).expect("schema is loaded");
        let mut errors = Vec::new();
        self.validate(schema, file, schema, value, "$", &mut errors);
        errors
    }

    fn validate(
        &self,
        schema: &Value,
        root_file: &str,
        root_schema: &Value,
        value: &Value,
        path: &str,
        errors: &mut Vec<String>,
    ) {
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let (file, target) = self.resolve_ref(root_file, root_schema, reference);
            let target_schema = self.pointer(&file, &target);
            self.validate(
                &target_schema,
                &file,
                self.schemas.get(&file).unwrap(),
                value,
                path,
                errors,
            );
            return;
        }

        if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
            let mut any_ok = false;
            let mut last_errors = Vec::new();
            for option in options {
                let mut option_errors = Vec::new();
                self.validate(
                    option,
                    root_file,
                    root_schema,
                    value,
                    path,
                    &mut option_errors,
                );
                if option_errors.is_empty() {
                    any_ok = true;
                    break;
                }
                last_errors = option_errors;
            }
            if !any_ok {
                errors.push(format!(
                    "{path}: no anyOf branch matched ({})",
                    last_errors.join("; ")
                ));
            }
            return;
        }

        if let Some(denied) = schema.get("not") {
            let mut denied_errors = Vec::new();
            self.validate(
                denied,
                root_file,
                root_schema,
                value,
                path,
                &mut denied_errors,
            );
            if denied_errors.is_empty() {
                errors.push(format!("{path}: matched a forbidden schema"));
            }
        }

        if let Some(expected) = schema.get("const") {
            if value != expected {
                errors.push(format!("{path}: expected const {expected}, got {value}"));
            }
        }

        if let Some(values) = schema.get("enum").and_then(Value::as_array) {
            if !values.iter().any(|candidate| candidate == value) {
                errors.push(format!("{path}: {value} is not one of {values:?}"));
            }
        }

        if let Some(kind) = schema.get("type").and_then(Value::as_str) {
            let ok = match kind {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "integer" => value.is_i64() || value.is_u64(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                "null" => value.is_null(),
                other => panic!("unsupported schema type {other}"),
            };
            if !ok {
                errors.push(format!("{path}: expected {kind}, got {value}"));
                return;
            }
        }

        if let Some(text) = value.as_str() {
            let length = text.chars().count();
            if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64) {
                if length < minimum as usize {
                    errors.push(format!("{path}: shorter than {minimum}"));
                }
            }
            if let Some(maximum) = schema.get("maxLength").and_then(Value::as_u64) {
                if length > maximum as usize {
                    errors.push(format!("{path}: longer than {maximum}"));
                }
            }
            if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
                let regex = Regex::new(pattern).expect("contract pattern compiles");
                if !regex.is_match(text) {
                    errors.push(format!("{path}: {text:?} does not match {pattern}"));
                }
            }
        }

        if let Some(number) = value.as_f64() {
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64) {
                if number < minimum {
                    errors.push(format!("{path}: {number} is below {minimum}"));
                }
            }
            if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64) {
                if number > maximum {
                    errors.push(format!("{path}: {number} is above {maximum}"));
                }
            }
        }

        if let Some(items) = value.as_array() {
            if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64) {
                if items.len() < minimum as usize {
                    errors.push(format!("{path}: fewer than {minimum} items"));
                }
            }
            if schema.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
                let mut seen = BTreeSet::new();
                for item in items {
                    let encoded = serde_json::to_string(item).unwrap();
                    if !seen.insert(encoded) {
                        errors.push(format!("{path}: duplicate item"));
                    }
                }
            }
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    self.validate(
                        item_schema,
                        root_file,
                        root_schema,
                        item,
                        &format!("{path}[{index}]"),
                        errors,
                    );
                }
            }
        }

        if let Some(object) = value.as_object() {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(key) {
                        errors.push(format!("{path}: missing required {key:?}"));
                    }
                }
            }
            let properties = schema
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (key, child) in object {
                if let Some(child_schema) = properties.get(key) {
                    self.validate(
                        child_schema,
                        root_file,
                        root_schema,
                        child,
                        &format!("{path}.{key}"),
                        errors,
                    );
                } else {
                    match schema.get("additionalProperties") {
                        Some(Value::Bool(false)) => {
                            errors.push(format!("{path}: unexpected property {key:?}"))
                        }
                        Some(Value::Object(_)) => {
                            let extra = schema.get("additionalProperties").unwrap();
                            self.validate(
                                extra,
                                root_file,
                                root_schema,
                                child,
                                &format!("{path}.{key}"),
                                errors,
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn resolve_ref(
        &self,
        root_file: &str,
        _root_schema: &Value,
        reference: &str,
    ) -> (String, String) {
        match reference.split_once('#') {
            Some((file, pointer)) if !file.is_empty() => (file.to_string(), pointer.to_string()),
            Some((_, pointer)) => (root_file.to_string(), pointer.to_string()),
            None if !reference.is_empty() => (reference.to_string(), String::new()),
            None => (root_file.to_string(), String::new()),
        }
    }

    fn pointer(&self, file: &str, pointer: &str) -> Value {
        let schema = self
            .schemas
            .get(file)
            .unwrap_or_else(|| panic!("contract references unknown schema {file}"));
        if pointer.is_empty() {
            return schema.clone();
        }
        let mut current = schema;
        for token in pointer.trim_start_matches('/').split('/') {
            let token = token.replace("~1", "/").replace("~0", "~");
            current = current
                .get(&token)
                .unwrap_or_else(|| panic!("{file} has no pointer {pointer}"));
        }
        current.clone()
    }

    fn all_refs(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (file, schema) in &self.schemas {
            collect_refs(file, schema, &mut out);
        }
        out
    }
}

fn collect_refs(file: &str, value: &Value, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                out.push((file.to_string(), reference.to_string()));
            }
            for child in object.values() {
                collect_refs(file, child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(file, item, out);
            }
        }
        _ => {}
    }
}

fn contracts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts")
}

fn validator() -> Validator {
    Validator::load(&contracts_dir())
}

fn assert_valid(file: &str, value: &Value) {
    let errors = validator().validate_root(file, value);
    assert!(
        errors.is_empty(),
        "contract {} rejected:\n{}",
        file,
        errors.join("\n")
    );
}

fn assert_valid_def(file: &str, def: &str, value: &Value) {
    let validator = validator();
    let schema = validator.schemas[file].clone();
    let target = schema["$defs"][def].clone();
    let mut errors = Vec::new();
    validator.validate(&target, file, &schema, value, "$", &mut errors);
    assert!(
        errors.is_empty(),
        "contract {}#/$defs/{} rejected:\n{}",
        file,
        def,
        errors.join("\n")
    );
}

#[test]
fn contract_ids_match_the_crate() {
    let validator = validator();
    assert_eq!(
        validator.schemas["resource_fabric_v1.schema.json"]["$id"],
        tofu_resource_fabric::CONTRACT
    );
    assert_eq!(
        validator.schemas["resource_fabric_v1.schema.json"]["x-tofu-storage-records"]
            ["remote_access_config"],
        tofu_resource_fabric::remote_access::CONFIG_NAMESPACE
    );
    assert_eq!(
        validator.schemas["resource_fabric_v1.schema.json"]["x-tofu-storage-records"]
            ["gdrive_authorization"],
        tofu_resource_fabric::gdrive::AUTHORIZATION_NAMESPACE
    );
    assert_eq!(
        validator.schemas["resource_fabric_v1.schema.json"]["x-tofu-storage-records"]["hub_items"],
        tofu_resource_fabric::hub::HUB_ITEMS_NAMESPACE
    );
    assert_eq!(
        validator.schemas["resource_fabric_v1.schema.json"]["x-tofu-storage-records"]
            ["hub_credentials"],
        tofu_resource_fabric::hub::HUB_CREDENTIALS_NAMESPACE
    );
    assert_eq!(
        validator.schemas["distributed_workspace_v1.schema.json"]["$id"],
        tofu_resource_fabric::WORKSPACE_CONTRACT
    );
    assert_eq!(
        validator.schemas["service_resource_v1.schema.json"]["$id"],
        tofu_resource_fabric::SERVICE_CONTRACT
    );
    // The service contract exposes the same shape at its root and as the
    // cross-file `$defs/service` reference; they must not drift.
    let service = &validator.schemas["service_resource_v1.schema.json"];
    assert_eq!(service["required"], service["$defs"]["service"]["required"]);
    assert_eq!(
        service["properties"],
        service["$defs"]["service"]["properties"]
    );
}

#[test]
fn every_cross_file_reference_resolves() {
    let validator = validator();
    for (file, reference) in validator.all_refs() {
        let (target_file, pointer) =
            validator.resolve_ref(&file, &validator.schemas[&file], &reference);
        let _ = validator.pointer(&target_file, &pointer);
    }
}

#[test]
fn the_fixture_inventory_validates() {
    let inventory = fixture_inventory();
    inventory.validate().unwrap();
    assert_valid(
        "resource_fabric_v1.schema.json",
        &serde_json::to_value(&inventory).unwrap(),
    );
}

#[test]
fn resolved_paths_and_uris_validate() {
    let inventory = fixture_inventory();
    let workspace = WorkspaceId::parse("myproject").unwrap();
    let resolved = resolve(&inventory, &workspace, "backend/src/main.py", 1_000.0).unwrap();
    assert_valid_def(
        "distributed_workspace_v1.schema.json",
        "resolvedPath",
        &serde_json::to_value(&resolved).unwrap(),
    );
    let uri = resolved.uri();
    let by_uri = resolve_uri(&inventory, &uri, 1_000.0).unwrap();
    assert_valid_def(
        "distributed_workspace_v1.schema.json",
        "resourcePath",
        &serde_json::to_value(&by_uri).unwrap(),
    );
}

#[test]
fn placement_decisions_validate() {
    let inventory = fixture_inventory();
    let request = PlacementRequest {
        policy: PlacementPolicy::default(),
        operation: OperationKind::Read,
        required_capabilities: BTreeSet::new(),
        workspace_id: Some(WorkspaceId::parse("myproject").unwrap()),
        path: Some("backend/src/main.py".into()),
        resource_id: None,
        preferred_nodes: Vec::new(),
        required_labels: BTreeSet::new(),
        signals: BTreeMap::from([(
            tofu_resource_fabric::NodeId::parse("backend-server").unwrap(),
            PlacementSignals {
                free_ratio: Some(0.5),
                cost_ratio: Some(0.2),
            },
        )]),
    };
    let decision = place(&inventory, &request, 1_000.0).unwrap();
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "placementDecision",
        &serde_json::to_value(&decision).unwrap(),
    );
}

#[test]
fn version_states_and_receipts_validate() {
    let version = FileVersion {
        node_id: tofu_resource_fabric::NodeId::parse("backend-server").unwrap(),
        resource_id: ResourceId::parse("backend").unwrap(),
        filesystem_id: "fs-backend".into(),
        relative: "src/main.py".into(),
        size: 10,
        mtime_ms: 1_700_000_000_000,
        content_sha256: Some("a".repeat(64)),
        generation: Some(1),
        authority: VersionAuthority::Ssh,
    };
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "fileVersion",
        &serde_json::to_value(&version).unwrap(),
    );
    for state in [
        check_write(None, None).unwrap(),
        check_write(Some(&version), Some(&version)).unwrap(),
        check_write(Some(&version), None).unwrap(),
        check_write(None, Some(&version)).unwrap(),
    ] {
        assert_valid_def(
            "resource_fabric_v1.schema.json",
            "versionState",
            &serde_json::to_value(&state).unwrap(),
        );
    }

    let receipt = ExecutionReceipt {
        call_id: tofu_resource_fabric::ids::CallId::parse("call-1").unwrap(),
        node_id: tofu_resource_fabric::NodeId::parse("backend-server").unwrap(),
        resource_id: Some(ResourceId::parse("backend").unwrap()),
        access: Some(tofu_resource_fabric::AccessKind::Ssh),
        operation: OperationKind::Write,
        outcome: ExecutionOutcome::Unknown { detail: None },
        started_at: Some(10.0),
        finished_at: Some(11.0),
        detail: None,
    };
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "executionReceipt",
        &serde_json::to_value(&receipt).unwrap(),
    );
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "retryDecision",
        &serde_json::to_value(decide(receipt.operation, &receipt.outcome)).unwrap(),
    );
}

#[test]
fn plans_and_service_topologies_validate_through_their_fragments() {
    let inventory = fixture_inventory();
    let plan = ExecutionPlan {
        steps: vec![PlanStep {
            id: tofu_resource_fabric::ids::StepId::parse("read").unwrap(),
            depends_on: Vec::new(),
            request: PlacementRequest {
                policy: PlacementPolicy {
                    mode: PlacementMode::WorkspaceAffinity,
                    node_id: None,
                    capability: None,
                },
                operation: OperationKind::Read,
                required_capabilities: BTreeSet::new(),
                workspace_id: Some(WorkspaceId::parse("myproject").unwrap()),
                path: Some("backend/src/main.py".into()),
                resource_id: None,
                preferred_nodes: Vec::new(),
                required_labels: BTreeSet::new(),
                signals: BTreeMap::new(),
            },
            status: StepStatus::Pending,
            assigned_node: None,
            assigned_resource: None,
        }],
    };
    plan.validate().unwrap();
    let placements = plan.clone().annotate(&inventory, 1_000.0);
    for placement in &placements {
        assert_valid_def(
            "resource_fabric_v1.schema.json",
            "stepPlacement",
            &serde_json::to_value(placement).unwrap(),
        );
    }
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "executionPlan",
        &serde_json::to_value(&plan).unwrap(),
    );

    let service: ServiceEntry = serde_json::from_value(json!({
        "id": "backend",
        "node_id": "backend-server",
        "protocol": "http",
        "environment": "test",
        "health": "healthy",
        "dependencies": ["inference"]
    }))
    .unwrap();
    assert_valid(
        "service_resource_v1.schema.json",
        &serde_json::to_value(&service).unwrap(),
    );
}

#[test]
fn the_resource_center_validates() {
    let center = resource_center(&fixture_inventory(), 1_000.0);
    let mut value = serde_json::to_value(&center).unwrap();
    value["discovered"] = json!({
        "workspaces":[{"node_id":"backend-server","directory_id":"source","name":"Read source"}],
        "services":[{"id":"reports","address":"tofu://service/reports","providers":[
            {"node_id":"backend-server","protocol":"https"}
        ]}]
    });
    assert_valid_def("resource_fabric_v1.schema.json", "resourceCenter", &value);
    assert!(center.counts.nodes >= center.counts.nodes_online);
}

#[test]
fn the_guard_rejects_broken_shapes() {
    let validator = validator();
    let mut inventory = serde_json::to_value(fixture_inventory()).unwrap();
    inventory["nodes"][0]["resources"][0]["declared"][0] = json!("workspace.READ");
    let errors = validator.validate_root("resource_fabric_v1.schema.json", &inventory);
    assert!(
        errors.iter().any(|error| error.contains("does not match")),
        "{errors:?}"
    );

    let mut missing = serde_json::to_value(fixture_inventory()).unwrap();
    missing.as_object_mut().unwrap().remove("nodes");
    let errors = validator.validate_root("resource_fabric_v1.schema.json", &missing);
    assert!(errors
        .iter()
        .any(|error| error.contains("missing required \"nodes\"")));

    let mut unexpected = serde_json::to_value(fixture_inventory()).unwrap();
    unexpected["extra"] = json!(true);
    let errors = validator.validate_root("resource_fabric_v1.schema.json", &unexpected);
    assert!(errors
        .iter()
        .any(|error| error.contains("unexpected property \"extra\"")));

    let mut bad_id = serde_json::to_value(fixture_inventory()).unwrap();
    bad_id["nodes"][0]["id"] = json!("a/b");
    let errors = validator.validate_root("resource_fabric_v1.schema.json", &bad_id);
    assert!(errors.iter().any(|error| error.contains("does not match")));
}

#[test]
fn errors_serialize_as_the_contract_describes() {
    let error = tofu_resource_fabric::FabricError::new(codes::NO_CANDIDATE, "no candidate")
        .with_reason("missing capabilities: workspace.read");
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "fabricError",
        &serde_json::to_value(&error).unwrap(),
    );
    assert_eq!(error.code, codes::NO_CANDIDATE);
}

#[test]
fn a_capability_is_namespaced_and_opaque() {
    assert_eq!(capability("workspace.read").as_str(), "workspace.read");
    assert!(tofu_resource_fabric::Capability::parse("read").is_err());
    let inventory: Inventory = fixture_inventory();
    assert!(inventory.validate().is_ok());
}

#[test]
fn v2_manifest_network_export_capability_and_graph_contracts_validate() {
    use tofu_resource_fabric::capability::{
        BidirectionalPermission, ResourceCapabilityReport, ResourceDimension,
    };
    use tofu_resource_fabric::discovery::{
        AcceleratorFact, ComputeFacts, DeclaredModel, DiscoveryPolicy, DiscoveryScope,
        DiscoverySource, DiscoveryState, DynamicState, InventoryDelta, InventoryMeta,
        ManifestNodeKind, NetworkExportPolicy, NetworkFacts, NodeIdentityFacts, NodeManifest,
        ProtocolFeatures, ProtocolNegotiation, RuntimeFacts, ToolchainFact, MANIFEST_DELTA_SCHEMA,
        MANIFEST_SCHEMA,
    };
    use tofu_resource_fabric::ids::{GrantId, NodeId, ServiceId};
    use tofu_resource_fabric::network::{
        place_network, BridgeKind, DataClassification, DataPolicy, EvidenceSource,
        NetworkObservation, NetworkPlacementRequest, NetworkServiceExport, NetworkTopology,
        ReachabilityState, TaskNetworkGrant,
    };
    use tofu_resource_fabric::resource_graph::ResourceGraph;
    use tofu_resource_fabric::AccessKind;

    let obs = NetworkObservation {
        source_node_id: NodeId::parse("frontend-server").unwrap(),
        target: "registered:github".into(),
        access_kind: AccessKind::Native,
        protocol: "https".into(),
        state: ReachabilityState::Reachable,
        evidence_source: EvidenceSource::RealRequest,
        observed_at: 1_000.0,
        ttl_seconds: 300.0,
        revision: 3,
        http_status: Some(200),
        latency_ms: Some(18.5),
        detail: None,
    };
    assert_valid(
        "network_observation_v1.schema.json",
        &json!({"observations": [obs]}),
    );

    let manifest = NodeManifest {
        schema: MANIFEST_SCHEMA.into(),
        protocol: Some(ProtocolNegotiation {
            bridge_version: 3,
            features: ProtocolFeatures::full_v1(),
        }),
        node: NodeIdentityFacts {
            id: NodeId::parse("frontend-server").unwrap(),
            name: "Frontend Server".into(),
            kind: ManifestNodeKind::Server,
            platform: "linux".into(),
            architecture: "x86_64".into(),
            boot_id: Some("boot-1".into()),
            home_id: Some(NodeId::parse("home").unwrap()),
        },
        inventory: InventoryMeta {
            generation: 1,
            discovery_state: DiscoveryState::Complete,
            discovery_source: DiscoverySource::Native,
            collected_at: 1_000.0,
            ttl_seconds: 300.0,
        },
        compute: Some(ComputeFacts {
            cpu_cores: Some(16),
            memory_gib: Some(64.0),
            accelerators: vec![AcceleratorFact {
                kind: "gpu".into(),
                model: Some("L40S".into()),
                count: 1,
                memory_gib_per_device: Some(48.0),
            }],
        }),
        storage: None,
        runtime: Some(RuntimeFacts {
            toolchains: BTreeMap::from([(
                "node".into(),
                ToolchainFact {
                    available: true,
                    version: Some("22.6.0".into()),
                },
            )]),
            shells: vec!["sh".into()],
        }),
        network: Some(NetworkFacts {
            connection_kind: Some("direct".into()),
            reachability: vec![obs.clone()],
            exported_services: Vec::new(),
            gateway_refs: Vec::new(),
        }),
        models: vec![DeclaredModel {
            resource_id: ResourceId::parse("frontend.llm").unwrap(),
            service_id: ServiceId::parse("local-llm").unwrap(),
            name: Some("local".into()),
            protocol: "openai".into(),
            endpoint_ref: Some("http://127.0.0.1:8000/v1".into()),
            models: vec!["qwen".into()],
            context_limit: Some(32768),
            authorization: "required".into(),
        }],
        services: Vec::new(),
        interaction: None,
        dynamic_state: Some(DynamicState {
            cpu_load_1m: Some(0.5),
            memory_available_gib: Some(48.0),
            accelerator_free_gib: Some(40.0),
            active_tasks: Some(1),
            observed_at: 1_000.0,
        }),
        capabilities: BTreeSet::from([capability("workspace.read")]),
        policy: Some(DiscoveryPolicy {
            network_export: NetworkExportPolicy::DeclaredOnly,
            discovery_scope: DiscoveryScope::RegisteredResources,
        }),
    };
    assert_valid(
        "node_manifest_v1.schema.json",
        &serde_json::to_value(&manifest).unwrap(),
    );

    let delta = InventoryDelta {
        schema: MANIFEST_DELTA_SCHEMA.into(),
        node_id: NodeId::parse("frontend-server").unwrap(),
        boot_id: Some("boot-1".into()),
        base_generation: 1,
        generation: 2,
        collected_at: 1_005.0,
        ttl_seconds: 300.0,
        dynamic_state: manifest.dynamic_state.clone(),
        runtime: None,
        network_observations: vec![obs.clone()],
        capabilities: None,
        added_roots: Vec::new(),
        removed_root_ids: Vec::new(),
        added_models: Vec::new(),
        removed_model_ids: Vec::new(),
        added_services: Vec::new(),
        removed_service_ids: Vec::new(),
    };
    assert_valid_def(
        "node_manifest_v1.schema.json",
        "inventoryDelta",
        &serde_json::to_value(&delta).unwrap(),
    );

    let export = NetworkServiceExport {
        id: "exp-github".into(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        owner_home_id: Some(NodeId::parse("home").unwrap()),
        bridge_kind: BridgeKind::ServiceRelay,
        target: "registered:github".into(),
        service_scope: "repo.read".into(),
        protocol: "https".into(),
        home_allowed: true,
        node_exported: true,
        resource_allowed: true,
        allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
        allowed_task_scopes: BTreeSet::new(),
        max_hops: 1,
        data_policy: DataPolicy {
            allow_source_egress: false,
            max_classification: DataClassification::Public,
            allowed_environments: BTreeSet::new(),
        },
        expires_at: None,
        revoked: false,
    };
    let grant = TaskNetworkGrant {
        id: GrantId::parse("tg-1").unwrap(),
        task_id: "task-1".into(),
        export_id: "exp-github".into(),
        consumer_node_id: NodeId::parse("backend-server").unwrap(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        target: "registered:github".into(),
        bridge_kind: BridgeKind::ServiceRelay,
        granted_at: 990.0,
        expires_at: Some(2_000.0),
        revoked: false,
        settled: false,
        settled_reason: None,
        data_policy: DataPolicy::default(),
    };
    assert_valid(
        "network_service_export_v1.schema.json",
        &json!({"exports": [export], "task_grants": [grant]}),
    );

    let mut inventory = fixture_inventory();
    inventory.manifests.push(manifest);
    inventory.network_observations.push(obs);
    inventory.network_exports.push(export);
    inventory.task_network_grants.push(grant);
    inventory.validate().unwrap();
    assert_valid(
        "resource_fabric_v1.schema.json",
        &serde_json::to_value(&inventory).unwrap(),
    );

    let topology = NetworkTopology::build(&inventory, 1_010.0).unwrap();
    let matrix = topology.matrix(&inventory, 1_010.0);
    assert_valid_def(
        "network_observation_v1.schema.json",
        "reachabilityMatrix",
        &serde_json::to_value(&matrix).unwrap(),
    );

    let req = NetworkPlacementRequest {
        task_id: Some("task-1".into()),
        task_scope: None,
        consumer_node_id: NodeId::parse("backend-server").unwrap(),
        home_id: Some(NodeId::parse("home").unwrap()),
        target: "registered:github".into(),
        protocol: "https".into(),
        configured_proxy_available: false,
        data_classification: DataClassification::Public,
        requires_source_egress: false,
        preferred_provider_nodes: Vec::new(),
        excluded_provider_nodes: BTreeSet::new(),
    };
    assert_valid_def(
        "network_service_export_v1.schema.json",
        "networkPlacementRequest",
        &serde_json::to_value(&req).unwrap(),
    );
    let decision = place_network(&inventory, &req, 1_010.0).unwrap();
    assert_valid_def(
        "network_service_export_v1.schema.json",
        "networkPlacementDecision",
        &serde_json::to_value(&decision).unwrap(),
    );

    let graph = ResourceGraph::project(&inventory, 1_010.0).unwrap();
    assert_valid(
        "resource_graph_v1.schema.json",
        &serde_json::to_value(&graph).unwrap(),
    );

    let cap_report = ResourceCapabilityReport {
        schema: tofu_resource_fabric::CAPABILITY_CONTRACT.into(),
        resource_id: ResourceId::parse("backend").unwrap(),
        dimension: ResourceDimension::Storage,
        declared: BTreeSet::from([capability("workspace.read")]),
        granted: BTreeSet::from([capability("workspace.read")]),
        available: BTreeSet::from([capability("workspace.read")]),
        effective: BTreeSet::from([capability("workspace.read")]),
        usable: BTreeSet::from([capability("workspace.read")]),
        network_permission: Some(BidirectionalPermission::evaluate(true, true, true, true)),
    };
    assert_valid(
        "resource_capability_v1.schema.json",
        &serde_json::to_value(&cap_report).unwrap(),
    );

    let center = resource_center(&inventory, 1_010.0);
    assert_valid_def(
        "resource_fabric_v1.schema.json",
        "resourceCenter",
        &serde_json::to_value(&center).unwrap(),
    );
}

#[test]
fn resource_supply_charter_and_health_validate_against_schema() {
    use tofu_resource_fabric::supply::{
        build_waterfall, ResourceCharter, ResourceOpportunity, SupplyFailureClass,
        SupplyHealthLedger, SupplyTier, SupplyUnit,
    };

    let now = 1_700_000_000_000;
    let charter = ResourceCharter::global_default(now);
    let mut ledger = SupplyHealthLedger::default();
    let health_rec = ledger.record_failure(
        "opencode:model-a",
        SupplyFailureClass::RateLimited,
        "429 upstream throttle",
        None,
        now,
    );
    let units = vec![
        SupplyUnit {
            id: "opencode:model-a".into(),
            label: "OpenCode Free A".into(),
            provider: "OpenCode".into(),
            tier: SupplyTier::Free,
            runtime: Some("opencode_acp".into()),
            model_id: Some("opencode/model-a".into()),
            family: Some("opencode".into()),
            local_only: false,
            enabled: true,
            resets_at_ms: None,
            expires_at_ms: None,
            used_percent: None,
            unit_cost_usd_per_mtok: Some(0.0),
        },
        SupplyUnit {
            id: "sub:codex".into(),
            label: "Codex Subscription".into(),
            provider: "Codex".into(),
            tier: SupplyTier::ExpiringQuota,
            runtime: None,
            model_id: Some("gpt-5.4".into()),
            family: Some("openai".into()),
            local_only: false,
            enabled: true,
            resets_at_ms: Some(now + 3_600_000),
            expires_at_ms: None,
            used_percent: Some(32.0),
            unit_cost_usd_per_mtok: None,
        },
    ];
    let waterfall = build_waterfall(&units, &ledger, now);
    let opportunities = vec![ResourceOpportunity {
        id: "opp-1".into(),
        kind: "expiring_quota".into(),
        title: "Codex window resets soon".into(),
        detail: "68% remaining before reset".into(),
        tone: "accent".into(),
        action_kind: Some("open_settings_tab".into()),
        action_target: Some("subscriptions".into()),
    }];
    let doc = json!({
        "charter": charter,
        "waterfall": waterfall,
        "health": [health_rec],
        "opportunities": opportunities,
    });
    assert_valid("resource_supply_v1.schema.json", &doc);
}
