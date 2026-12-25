//! `tofu-fabric` — standalone CLI and SSH remote `workspace-transport-v1`
//! helper for the pure-Rust Resource Fabric.
//!
//! Every command reads one JSON object and writes one JSON object. Failures
//! are `{"ok":false,"error":{"code","message","reasons"}}` with exit code 2;
//! usage errors exit 64. The command never reads a secret: credentials appear
//! only as references already present in the projection.

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::access::SshAccess;
use tofu_resource_fabric::adapters::ssh::{
    build_command, parse_discovery_output, RemoteOp, SshTransport,
};
use tofu_resource_fabric::adapters::WorkspaceTransport;
use tofu_resource_fabric::discovery::{apply_delta, InventoryDelta, NodeManifest};
use tofu_resource_fabric::domain::Inventory;
use tofu_resource_fabric::error::{codes, FabricError, Result};
use tofu_resource_fabric::graph::ExecutionPlan;
use tofu_resource_fabric::inventory::InventoryProjection;
use tofu_resource_fabric::joint_placement::{place_joint, JointPlacementRequest};
use tofu_resource_fabric::network::{
    place_network, settle_task_grants, NetworkObservation, NetworkPlacementRequest,
    NetworkTopology, ReachabilityTable, TaskNetworkGrant,
};
use tofu_resource_fabric::path::RootPath;
use tofu_resource_fabric::placement::PlacementRequest;
use tofu_resource_fabric::policy::OperationKind;
use tofu_resource_fabric::receipt::{decide, ExecutionOutcome};
use tofu_resource_fabric::resource_graph::ResourceGraph;
use tofu_resource_fabric::service::{validate_services, ServiceEntry, Topology};
use tofu_resource_fabric::summary::resource_center;
use tofu_resource_fabric::versioning::{check_write, FileVersion};
use tofu_resource_fabric::{place, resolve, resolve_uri, NodeId, ResourceId};

const USAGE: &str = "\
tofu-fabric <command> [--input FILE]

Commands:
  self-check          contract ids, version and available commands
  build-inventory     InventoryProjection -> normalized Inventory + summary
  validate            Inventory -> validation and counts
  resource-center     Inventory -> compact UI/Agent projection
  resolve             {inventory, workspace_id, path, now?} -> ResolvedPath
  resolve-uri         {inventory, uri, now?} -> ResourcePath
  place               {inventory, request, now?} -> PlacementDecision
  capabilities        {inventory, resource_id, path?, now?} -> capability sets
  version-check       {expected, current} -> fresh/conflict/unknown
  retry               {operation, outcome} -> retry/reconcile/stop
  plan                {plan, inventory?, now?} -> order/groups/placements
  service-topology    {services, failed?} -> order/impacted
  ssh-argv            {access, op} -> local ssh argv (no body)
  ssh-parse-discovery {node_id, name, stdout, now?, ttl_seconds?} -> NodeManifest
  ssh-exec            {access, root, node_id, resource_id, filesystem_id, action, ...} -> live SSH result
  apply-manifest      {manifest} -> validated NodeManifest
  apply-delta         {current, delta, now?} -> Applied | ResyncRequired
  network-observe     {existing?, incoming, now?} -> merged NetworkObservation[]
  network-topology    {inventory, now?} -> ReachabilityMatrix
  network-place       {inventory, request, now?} -> NetworkPlacementDecision
  network-settle-task {grants, task_id, reason?} -> settled grants + ids
  resource-graph      {inventory, now?} -> ResourceGraph
  joint-place         {inventory, request, now?} -> JointPlacementDecision

Input is JSON on stdin unless --input FILE is given.";

fn main() -> ExitCode {
    #[cfg(unix)]
    {
        use tofu_resource_fabric::migration::{run_workspace_transport, WORKSPACE_TRANSPORT};
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(WORKSPACE_TRANSPORT) {
            return run_workspace_transport(args.collect());
        }
    }
    match run() {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            let payload = json!({"ok": false, "error": error});
            println!("{payload}");
            if error.code == codes::INVALID && error.message == "usage" {
                eprintln!("{USAGE}");
                ExitCode::from(64)
            } else {
                ExitCode::from(2)
            }
        }
    }
}

fn run() -> Result<Value> {
    let mut args = std::env::args().skip(1);
    let command = args
        .next()
        .ok_or_else(|| FabricError::new(codes::INVALID, "usage").with_reason(USAGE))?;
    let mut input_path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" => {
                input_path =
                    Some(args.next().ok_or_else(|| {
                        FabricError::new(codes::INVALID, "--input requires a path")
                    })?);
            }
            "-h" | "--help" => return Ok(json!({"ok": true, "usage": USAGE})),
            other => {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("unknown argument {other:?}"),
                ))
            }
        }
    }
    let raw = match input_path {
        Some(path) => read_input_file(&path)?,
        None => {
            let mut buffer = String::new();
            std::io::stdin()
                .read_to_string(&mut buffer)
                .map_err(|error| {
                    FabricError::new(codes::INVALID, format!("cannot read stdin: {error}"))
                })?;
            buffer
        }
    };
    dispatch(&command, &raw)
}

fn read_input_file(path: &str) -> Result<String> {
    let mut file = tofu_resource_fabric::workspace_file::open_regular_nofollow(Path::new(path))
        .map_err(|error| {
            FabricError::new(codes::INVALID, format!("cannot read {path}: {error}"))
        })?;
    let mut buffer = String::new();
    file.read_to_string(&mut buffer).map_err(|error| {
        FabricError::new(codes::INVALID, format!("cannot read {path}: {error}"))
    })?;
    Ok(buffer)
}

fn parse<T: for<'de> Deserialize<'de>>(raw: &str) -> Result<T> {
    serde_json::from_str(raw)
        .map_err(|error| FabricError::new(codes::INVALID, format!("invalid JSON input: {error}")))
}

fn clock(value: Option<f64>) -> Result<f64> {
    match value {
        Some(value) if value.is_finite() && value >= 0.0 => Ok(value),
        Some(_) => Err(FabricError::new(
            codes::INVALID,
            "now must be a finite non-negative timestamp",
        )),
        None => Ok(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0)),
    }
}

fn dispatch(command: &str, raw: &str) -> Result<Value> {
    match command {
        "self-check" => Ok(json!({
            "ok": true,
            "version": tofu_resource_fabric::VERSION,
            "contracts": [
                tofu_resource_fabric::CONTRACT,
                tofu_resource_fabric::WORKSPACE_CONTRACT,
                tofu_resource_fabric::SERVICE_CONTRACT,
                tofu_resource_fabric::MANIFEST_CONTRACT,
                tofu_resource_fabric::RESOURCE_GRAPH_CONTRACT,
                tofu_resource_fabric::CAPABILITY_CONTRACT,
                tofu_resource_fabric::NETWORK_OBSERVATION_CONTRACT,
                tofu_resource_fabric::NETWORK_EXPORT_CONTRACT,
            ],
            "commands": [
                "self-check", "build-inventory", "validate", "resource-center",
                "resolve", "resolve-uri", "place", "capabilities", "version-check",
                "retry", "plan", "service-topology", "ssh-argv",
                "ssh-parse-discovery", "ssh-exec", "apply-manifest", "apply-delta",
                "network-observe", "network-topology", "network-place",
                "network-settle-task", "resource-graph", "joint-place",
            ],
        })),
        "build-inventory" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                projection: InventoryProjection,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let inventory = tofu_resource_fabric::inventory::build(&input.projection)?;
            let now = clock(input.now)?;
            Ok(json!({
                "ok": true,
                "inventory": inventory,
                "summary": counts(&inventory),
                "resource_center": resource_center(&inventory, now),
            }))
        }
        "validate" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
            }
            let input: Input = parse(raw)?;
            input.inventory.validate()?;
            Ok(json!({"ok": true, "summary": counts(&input.inventory)}))
        }
        "resource-center" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            input.inventory.validate()?;
            let now = clock(input.now)?;
            Ok(json!({
                "ok": true,
                "resource_center": resource_center(&input.inventory, now),
            }))
        }
        "resolve" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                workspace_id: tofu_resource_fabric::WorkspaceId,
                path: String,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let resolved = resolve(&input.inventory, &input.workspace_id, &input.path, now)?;
            Ok(json!({"ok": true, "resolution": resolved}))
        }
        "resolve-uri" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                uri: String,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let resolved = resolve_uri(&input.inventory, &input.uri, now)?;
            Ok(json!({"ok": true, "resolution": resolved}))
        }
        "place" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                request: PlacementRequest,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let decision = place(&input.inventory, &input.request, now)?;
            Ok(json!({"ok": true, "decision": decision}))
        }
        "capabilities" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                resource_id: ResourceId,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let (_, resource) = input
                .inventory
                .resource(&input.resource_id)
                .ok_or_else(|| {
                    FabricError::new(
                        codes::UNKNOWN_RESOURCE,
                        format!("resource {} is not registered", input.resource_id),
                    )
                })?;
            let granted = input
                .inventory
                .granted_capabilities(&input.resource_id, now);
            let effective = input.inventory.effective_capabilities(resource, now);
            let usable = match &input.path {
                Some(path) => input
                    .inventory
                    .usable_capabilities_for_path(resource, path, now)?,
                None => input.inventory.usable_capabilities(resource, now),
            };
            Ok(json!({
                "ok": true,
                "resource_id": input.resource_id,
                "declared": resource.declared,
                "granted": granted,
                "available": resource.available,
                "effective": effective,
                "usable": usable,
            }))
        }
        "version-check" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                #[serde(default)]
                expected: Option<FileVersion>,
                #[serde(default)]
                current: Option<FileVersion>,
            }
            let input: Input = parse(raw)?;
            let state = check_write(input.expected.as_ref(), input.current.as_ref())?;
            Ok(json!({"ok": true, "state": state}))
        }
        "retry" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                operation: OperationKind,
                outcome: ExecutionOutcome,
            }
            let input: Input = parse(raw)?;
            Ok(json!({"ok": true, "decision": decide(input.operation, &input.outcome)}))
        }
        "plan" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                plan: ExecutionPlan,
                #[serde(default)]
                inventory: Option<Inventory>,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let mut plan = input.plan;
            plan.validate()?;
            let order: Vec<String> = plan.order()?.iter().map(|id| id.to_string()).collect();
            let groups: Vec<Vec<String>> = plan
                .parallel_groups()?
                .iter()
                .map(|group| group.iter().map(|id| id.to_string()).collect())
                .collect();
            let placements = input
                .inventory
                .as_ref()
                .map(|inventory| plan.annotate(inventory, now));
            Ok(json!({
                "ok": true,
                "order": order,
                "parallel_groups": groups,
                "placements": placements,
                "plan": plan,
            }))
        }
        "service-topology" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                services: Vec<ServiceEntry>,
                #[serde(default)]
                failed: Option<tofu_resource_fabric::ServiceId>,
            }
            let input: Input = parse(raw)?;
            validate_services(&input.services)?;
            let topology = Topology::new(&input.services)?;
            let order: Vec<String> = topology
                .order()?
                .iter()
                .map(|service| service.id.to_string())
                .collect();
            let impacted = match input.failed {
                Some(failed) => Some(topology.impacted(&failed)?),
                None => None,
            };
            Ok(json!({"ok": true, "order": order, "impacted": impacted}))
        }
        "ssh-argv" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                access: SshAccess,
                op: RemoteOp,
            }
            let input: Input = parse(raw)?;
            let command = build_command(&input.access, &input.op)?;
            Ok(json!({
                "ok": true,
                "argv": command.argv,
                "stdin_bytes": command.stdin.map(|body| body.len()).unwrap_or(0),
            }))
        }
        "ssh-parse-discovery" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                node_id: NodeId,
                name: String,
                stdout: String,
                #[serde(default)]
                now: Option<f64>,
                #[serde(default)]
                ttl_seconds: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let ttl = input.ttl_seconds.unwrap_or(300.0);
            let manifest =
                parse_discovery_output(input.node_id, input.name, &input.stdout, now, ttl)?;
            Ok(json!({"ok": true, "manifest": manifest}))
        }
        "ssh-exec" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                access: SshAccess,
                root: String,
                node_id: NodeId,
                resource_id: ResourceId,
                filesystem_id: String,
                action: String,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                pattern: Option<String>,
                #[serde(default)]
                command: Option<String>,
                #[serde(default)]
                content: Option<String>,
                #[serde(default)]
                expected_version: Option<FileVersion>,
                #[serde(default)]
                name: Option<String>,
                #[serde(default)]
                now: Option<f64>,
                #[serde(default)]
                ttl_seconds: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let root = RootPath::parse(&input.root)?;
            let transport = SshTransport::new(
                input.access,
                root,
                input.node_id,
                input.resource_id,
                input.filesystem_id,
            )?;
            let map_err = |err: tofu_resource_fabric::adapters::TransportError| match err {
                tofu_resource_fabric::adapters::TransportError::VersionConflict {
                    current_digest,
                } => FabricError::new(
                    codes::VERSION_CONFLICT,
                    format!(
                        "remote file changed concurrently (current digest: {})",
                        current_digest.as_deref().unwrap_or("unknown")
                    ),
                ),
                tofu_resource_fabric::adapters::TransportError::Refused { detail } => {
                    FabricError::new(codes::INVALID, detail)
                }
                tofu_resource_fabric::adapters::TransportError::NotSent { detail, .. } => {
                    FabricError::new(codes::NODE_OFFLINE, detail)
                }
                tofu_resource_fabric::adapters::TransportError::ExecutedThenFailed { detail } => {
                    FabricError::new("remote_execution_failed", detail)
                }
                tofu_resource_fabric::adapters::TransportError::Unknown { detail } => {
                    FabricError::new(codes::VERSION_UNKNOWN, detail)
                }
            };
            match input.action.as_str() {
                "read" => {
                    let path = input.path.ok_or_else(|| {
                        FabricError::new(codes::INVALID, "ssh-exec read requires path")
                    })?;
                    let bytes = transport.read(&path).map_err(map_err)?;
                    let version = transport.stat(&path).map_err(map_err)?;
                    Ok(json!({
                        "ok": true,
                        "content": String::from_utf8_lossy(&bytes),
                        "version": version,
                    }))
                }
                "stat" => {
                    let path = input.path.ok_or_else(|| {
                        FabricError::new(codes::INVALID, "ssh-exec stat requires path")
                    })?;
                    let version = transport.stat(&path).map_err(map_err)?;
                    Ok(json!({"ok": true, "version": version}))
                }
                "write" => {
                    let path = input.path.ok_or_else(|| {
                        FabricError::new(codes::INVALID, "ssh-exec write requires path")
                    })?;
                    let content = input.content.ok_or_else(|| {
                        FabricError::new(codes::INVALID, "ssh-exec write requires content")
                    })?;
                    let written = transport
                        .write(&path, input.expected_version.as_ref(), content.as_bytes())
                        .map_err(map_err)?;
                    Ok(json!({
                        "ok": true,
                        "version": written.version,
                        "created": written.created,
                    }))
                }
                "list_dir" => {
                    let path = input.path.unwrap_or_else(|| input.root.clone());
                    let entries = transport.list_dir(&path).map_err(map_err)?;
                    Ok(json!({"ok": true, "entries": entries}))
                }
                "find_files" => {
                    let path = input.path.unwrap_or_else(|| input.root.clone());
                    let pattern = input.pattern.unwrap_or_default();
                    let files = transport.find_files(&path, &pattern).map_err(map_err)?;
                    Ok(json!({"ok": true, "files": files}))
                }
                "grep" => {
                    let path = input.path.unwrap_or_else(|| input.root.clone());
                    let pattern = input.pattern.ok_or_else(|| {
                        FabricError::new(codes::INVALID, "ssh-exec grep requires pattern")
                    })?;
                    let output = transport.grep(&path, &pattern).map_err(map_err)?;
                    Ok(json!({"ok": true, "output": output}))
                }
                "run" => {
                    let path = input.path.unwrap_or_else(|| input.root.clone());
                    let cmd = input.command.ok_or_else(|| {
                        FabricError::new(codes::INVALID, "ssh-exec run requires command")
                    })?;
                    let (exit_code, stdout, stderr) =
                        transport.run_command(&path, &cmd).map_err(map_err)?;
                    Ok(json!({
                        "ok": true,
                        "exit_code": exit_code,
                        "stdout": stdout,
                        "stderr": stderr,
                    }))
                }
                "discover" => {
                    let name = input.name.unwrap_or_else(|| "SSH Host".into());
                    let ttl = input.ttl_seconds.unwrap_or(300.0);
                    let manifest = match input.now {
                        Some(now) => transport.discover(&name, clock(Some(now))?, ttl),
                        None => transport.discover_now(&name, ttl),
                    }
                    .map_err(map_err)?;
                    Ok(json!({"ok": true, "manifest": manifest}))
                }
                other => Err(FabricError::new(
                    codes::INVALID,
                    format!("unknown ssh-exec action {other:?}"),
                )),
            }
        }
        "apply-manifest" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                manifest: NodeManifest,
            }
            let input: Input = parse(raw)?;
            input.manifest.validate()?;
            Ok(json!({"ok": true, "manifest": input.manifest}))
        }
        "apply-delta" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                current: NodeManifest,
                delta: InventoryDelta,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let outcome = apply_delta(&input.current, &input.delta, now)?;
            Ok(json!({"ok": true, "outcome": outcome}))
        }
        "network-observe" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                #[serde(default)]
                existing: Vec<NetworkObservation>,
                incoming: Vec<NetworkObservation>,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            let now = clock(input.now)?;
            let mut table = ReachabilityTable::from_observations(&input.existing, now)?;
            let mut applied = 0usize;
            for obs in input.incoming {
                if table.ingest(obs, now)? {
                    applied += 1;
                }
            }
            let observations: Vec<NetworkObservation> = table.all().into_iter().cloned().collect();
            Ok(json!({
                "ok": true,
                "applied": applied,
                "observations": observations,
            }))
        }
        "network-topology" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            input.inventory.validate()?;
            let now = clock(input.now)?;
            let topology = NetworkTopology::build(&input.inventory, now)?;
            let matrix = topology.matrix(&input.inventory, now);
            Ok(json!({"ok": true, "matrix": matrix}))
        }
        "network-place" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                request: NetworkPlacementRequest,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            input.inventory.validate()?;
            let now = clock(input.now)?;
            let decision = place_network(&input.inventory, &input.request, now)?;
            Ok(json!({"ok": true, "decision": decision}))
        }
        "network-settle-task" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                grants: Vec<TaskNetworkGrant>,
                task_id: String,
                #[serde(default)]
                reason: Option<String>,
            }
            let mut input: Input = parse(raw)?;
            let reason = input.reason.as_deref().unwrap_or("task_cancelled");
            let settled_ids = settle_task_grants(&mut input.grants, &input.task_id, reason);
            Ok(json!({
                "ok": true,
                "settled_ids": settled_ids,
                "grants": input.grants,
            }))
        }
        "resource-graph" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            input.inventory.validate()?;
            let now = clock(input.now)?;
            let graph = ResourceGraph::project(&input.inventory, now)?;
            Ok(json!({"ok": true, "graph": graph}))
        }
        "joint-place" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                inventory: Inventory,
                request: JointPlacementRequest,
                #[serde(default)]
                now: Option<f64>,
            }
            let input: Input = parse(raw)?;
            input.inventory.validate()?;
            let now = clock(input.now)?;
            let decision = place_joint(&input.inventory, &input.request, now)?;
            Ok(json!({"ok": true, "decision": decision}))
        }
        other => Err(FabricError::new(
            codes::INVALID,
            format!("unknown command {other:?}; use --help"),
        )),
    }
}

fn counts(inventory: &Inventory) -> Value {
    json!({
        "nodes": inventory.nodes.len(),
        "nodes_online": inventory.nodes.iter().filter(|node| node.is_reachable()).count(),
        "resources": inventory.nodes.iter().map(|node| node.resources.len()).sum::<usize>(),
        "workspaces": inventory.workspaces.len(),
        "services": inventory.services.len(),
        "grants": inventory.grants.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tofu_resource_fabric::workspace_file::HARD_READ_MAX_BYTES;

    #[test]
    fn read_input_file_allows_payloads_above_one_mib_and_rejects_directory() {
        let root = tempfile::tempdir().expect("tempdir");
        let large = root.path().join("large.json");
        let mut payload = String::from("{}");
        payload.push_str(&" ".repeat(HARD_READ_MAX_BYTES + 128));
        fs::write(&large, &payload).expect("write large");
        let read = read_input_file(large.to_str().expect("utf8 path")).expect("large payload");
        assert_eq!(read.len(), payload.len());
        assert!(dispatch("version-check", &read).is_ok());

        let err = read_input_file(root.path().to_str().expect("utf8 path"))
            .expect_err("directory rejected");
        assert_eq!(err.code, codes::INVALID);
    }

    #[cfg(unix)]
    #[test]
    fn read_input_file_rejects_symlinks_and_fifo_without_blocking() {
        use rustix::fs::{mknodat, FileType, Mode, CWD};
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().expect("tempdir");
        let target = root.path().join("target.json");
        fs::write(&target, "{}").expect("write target");

        let link = root.path().join("link.json");
        symlink(&target, &link).expect("symlink");
        let link_err =
            read_input_file(link.to_str().expect("utf8 path")).expect_err("symlink rejected");
        assert_eq!(link_err.code, codes::INVALID);

        let dangling = root.path().join("dangling.json");
        symlink(root.path().join("missing.json"), &dangling).expect("dangling symlink");
        let dangling_err = read_input_file(dangling.to_str().expect("utf8 path"))
            .expect_err("dangling symlink rejected");
        assert_eq!(dangling_err.code, codes::INVALID);

        let fifo = root.path().join("input.fifo");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).expect("mkfifo");
        let fifo_path = fifo.to_string_lossy().into_owned();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_input_file(&fifo_path));
        });
        let outcome = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("read_input_file blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert_eq!(outcome.expect_err("fifo rejected").code, codes::INVALID);
    }
}
