//! `tofu-fabric` — the JSON boundary between the Rust fabric and the Home's
//! Python glue.
//!
//! Every command reads one JSON object and writes one JSON object. Failures
//! are `{"ok":false,"error":{"code","message","reasons"}}` with exit code 2;
//! usage errors exit 64. The command never reads a secret: credentials appear
//! only as references already present in the projection.

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::access::SshAccess;
use tofu_resource_fabric::adapters::ssh::{build_command, RemoteOp};
use tofu_resource_fabric::domain::Inventory;
use tofu_resource_fabric::error::{codes, FabricError, Result};
use tofu_resource_fabric::graph::ExecutionPlan;
use tofu_resource_fabric::inventory::InventoryProjection;
use tofu_resource_fabric::placement::PlacementRequest;
use tofu_resource_fabric::policy::OperationKind;
use tofu_resource_fabric::receipt::{decide, ExecutionOutcome};
use tofu_resource_fabric::service::{validate_services, ServiceEntry, Topology};
use tofu_resource_fabric::summary::resource_center;
use tofu_resource_fabric::versioning::{check_write, FileVersion};
use tofu_resource_fabric::{place, resolve, resolve_uri, ResourceId};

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

Input is JSON on stdin unless --input FILE is given.";

fn main() -> ExitCode {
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
        Some(path) => std::fs::read_to_string(&path).map_err(|error| {
            FabricError::new(codes::INVALID, format!("cannot read {path}: {error}"))
        })?,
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
            ],
            "commands": [
                "self-check", "build-inventory", "validate", "resource-center",
                "resolve", "resolve-uri", "place", "capabilities", "version-check",
                "retry", "plan", "service-topology", "ssh-argv",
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
