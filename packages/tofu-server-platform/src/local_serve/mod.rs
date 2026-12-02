#![forbid(unsafe_code)]
//! Pure-Rust vertical cutover of `lib/local_serve/` (Wave 13B).

pub mod api;
pub mod catalog;
pub mod diagnose;
pub mod env;
pub mod plan;
pub mod probe;
pub mod process;
pub mod register;
pub mod store;
pub mod tool_defs;

use crate::error::{RpcError, RpcResult};
use serde_json::{Map, Value};
use std::path::Path;

#[derive(Debug, Default)]
pub struct LocalServeState;

fn empty_obj() -> Value {
    Value::Object(Map::new())
}

fn payload_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn payload_opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn payload_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn payload_u64(payload: &Value, key: &str, default: u64) -> u64 {
    payload.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn payload_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn payload_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn dispatch(_state: &mut LocalServeState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        // ── plan ─────────────────────────────────────────────────────
        "local_serve.plan_constants" => Ok(plan::plan_constants()),
        "local_serve.plan_launch" => {
            let empty = empty_obj();
            let inspection = payload.get("inspection").unwrap_or(&empty);
            let hardware = payload.get("hardware").unwrap_or(&empty);
            let engine = payload_opt_str(payload, "engine");
            let port = payload_i64(payload, "port", plan::MANAGED_PORT_BASE);
            Ok(plan::plan_launch(inspection, hardware, engine, port))
        }

        // ── probe ────────────────────────────────────────────────────
        "local_serve.inspect_model_path" => {
            let raw_path = payload_str(payload, "raw_path");
            let resolved_path = payload_str(payload, "resolved_path");
            let root_sep = payload
                .get("root_sep")
                .and_then(Value::as_str)
                .unwrap_or("/");
            Ok(probe::inspect_model_path(raw_path, resolved_path, root_sep))
        }
        "local_serve.probe_gpus" => {
            let timeout = payload_f64(payload, "timeout", 5.0);
            Ok(probe::probe_gpus(timeout))
        }

        // ── catalog ──────────────────────────────────────────────────
        "local_serve.catalog_data" => Ok(catalog::catalog_data()),
        "local_serve.evaluate_hardware" => {
            let empty = empty_obj();
            let hardware = payload.get("hardware").unwrap_or(&empty);
            let purpose = payload_opt_str(payload, "purpose");
            let limit = payload_i64(payload, "limit", 6);
            Ok(catalog::evaluate_hardware(hardware, purpose, limit))
        }
        "local_serve.cloud_alternative" => {
            let empty_arr = Value::Array(Vec::new());
            let empty = empty_obj();
            let candidates = payload.get("candidates").unwrap_or(&empty_arr);
            let pricing = payload.get("pricing").unwrap_or(&empty);
            Ok(catalog::cloud_alternative(candidates, pricing))
        }

        // ── tool_defs ────────────────────────────────────────────────
        "local_serve.tool_defs" => Ok(tool_defs::tool_defs_payload()),

        // ── diagnose ─────────────────────────────────────────────────
        "local_serve.diagnose_failure" => Ok(diagnose::diagnose_failure(
            payload.get("record"),
            payload.get("log_tail"),
        )),

        // ── process ──────────────────────────────────────────────────
        "local_serve.oom_pattern_strings" => Ok(process::oom_pattern_strings()),
        "local_serve.log_shows_oom" => Ok(process::log_shows_oom(payload_str(payload, "text"))),
        "local_serve.prepare_log_path" => Ok(process::prepare_log_path(
            payload_str(payload, "serve_root"),
            payload_str(payload, "instance_id"),
            payload_bool(payload, "rotate", false),
            payload.get("max_bytes").and_then(Value::as_u64),
        )),
        "local_serve.log_tail_for_instance" => Ok(process::log_tail_for_instance(
            payload_str(payload, "serve_root"),
            payload_str(payload, "instance_id"),
            payload_u64(payload, "max_bytes", 4000),
        )),
        "local_serve.write_setup_file" => process::write_setup_file(
            payload_str(payload, "serve_root"),
            payload_str(payload, "instance_id"),
            payload_str(payload, "content"),
        ),
        "local_serve.log_tail" => {
            let path = payload_str(payload, "path");
            let max_bytes = payload_u64(payload, "max_bytes", 4000);
            Ok(process::log_tail(path, max_bytes))
        }
        "local_serve.rotate_log" => {
            let path = payload_str(payload, "path");
            let max_bytes = payload.get("max_bytes").and_then(Value::as_u64);
            Ok(process::rotate_log(path, max_bytes))
        }
        "local_serve.apply_degrade" => {
            let empty = empty_obj();
            let step = payload.get("step").unwrap_or(&empty);
            Ok(process::apply_degrade(
                payload.get("argv"),
                payload.get("env"),
                step,
            ))
        }
        "local_serve.replay_degrade" => {
            let idx = payload_u64(payload, "degrade_index", 0) as usize;
            Ok(process::replay_degrade(
                payload.get("argv"),
                payload.get("env"),
                payload.get("degrade"),
                idx,
            ))
        }
        "local_serve.evaluate_start_failure" => Ok(process::evaluate_start_failure(payload)),
        "local_serve.port_plan" => Ok(process::port_plan(payload.get("rows"))),
        "local_serve.renew_terminal_port_patch" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            let port = payload_i64(payload, "port", 0);
            process::renew_terminal_port_patch(record, port)
        }
        "local_serve.format_setup_argv" => Ok(process::format_setup_argv(
            payload.get("argv"),
            payload.get("ctx"),
        )),
        "local_serve.format_setup_error" => Ok(process::format_setup_error(
            payload_str(payload, "stderr"),
            payload_str(payload, "stdout"),
        )),
        "local_serve.served_listed_check" => Ok(process::served_listed_check(
            payload_i64(payload, "status", 0),
            payload_str(payload, "body"),
            payload_str(payload, "served_name"),
        )),
        "local_serve.status_reconcile" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            let pid_alive = payload_bool(payload, "pid_alive", false);
            Ok(process::status_reconcile(record, pid_alive))
        }

        // ── env ──────────────────────────────────────────────────────
        "local_serve.env_check_disk_budget" => Ok(env::check_disk_budget(
            payload_str(payload, "engine"),
            payload.get("disk_free"),
            payload_opt_str(payload, "disk_probe_error"),
        )),
        "local_serve.env_find_llama_server" => {
            let dir = payload_str(payload, "env_dir");
            Ok(env::find_llama_server_in_dir(Path::new(dir))
                .map(Value::String)
                .unwrap_or(Value::Null))
        }
        "local_serve.env_engine_status" => Ok(env::engine_status(
            payload_str(payload, "engine"),
            payload_str(payload, "serve_root"),
            payload_opt_str(payload, "which_ollama"),
            payload_opt_str(payload, "which_llama_server"),
        )),
        "local_serve.env_resolve_launcher" => {
            let argv: Vec<String> = payload
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| {
                            v.as_str()
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(env::resolve_launcher(
                payload_opt_str(payload, "binary"),
                &argv,
            ))
        }
        "local_serve.env_launcher_env" => {
            let empty_map = Map::new();
            let empty = empty_obj();
            let base_env = payload
                .get("base_env")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let status = payload.get("status").unwrap_or(&empty);
            Ok(env::launcher_env(
                payload_str(payload, "engine"),
                base_env,
                status,
            ))
        }
        "local_serve.env_uv_bootstrap_plan" => Ok(env::uv_bootstrap_plan(
            payload_str(payload, "serve_root"),
            payload_opt_str(payload, "which_uv"),
        )),
        "local_serve.env_uv_install_plan" => Ok(env::uv_install_plan(
            payload_str(payload, "engine"),
            payload_str(payload, "uv"),
            payload_str(payload, "serve_root"),
        )),
        "local_serve.env_ollama_install_plan" => Ok(env::ollama_install_plan(
            payload_str(payload, "serve_root"),
            payload_opt_str(payload, "which_ollama"),
        )),
        "local_serve.env_llamacpp_install_plan" => Ok(env::llamacpp_install_plan(
            payload_str(payload, "serve_root"),
            payload_opt_str(payload, "which_llama_server"),
        )),
        "local_serve.env_finalize_binary" => Ok(env::finalize_binary(
            payload_str(payload, "engine"),
            payload_str(payload, "env_dir"),
            payload_opt_str(payload, "binary"),
        )),
        "local_serve.env_select_llamacpp_asset" => {
            let empty = empty_obj();
            let meta = payload.get("meta").unwrap_or(&empty);
            Ok(env::select_llamacpp_asset(meta))
        }
        "local_serve.env_format_error" => Ok(env::format_env_error(
            payload_str(payload, "kind"),
            payload_str(payload, "engine"),
            payload_str(payload, "detail"),
        )),

        // ── api ──────────────────────────────────────────────────────
        "local_serve.api_prepare_response" => {
            let empty = empty_obj();
            let inspection = payload.get("inspection").unwrap_or(&empty);
            let hardware = payload.get("hardware").filter(|v| !v.is_null());
            let plan = payload.get("plan").filter(|v| !v.is_null());
            let port_error = payload_opt_str(payload, "port_error");
            let no_port = payload_bool(payload, "no_port", false);
            Ok(api::prepare_response(
                inspection, hardware, plan, port_error, no_port,
            ))
        }
        "local_serve.api_check_personal_owner" => api::check_personal_owner(
            payload_i64(payload, "owner_user_id", 0),
            payload_i64(payload, "personal_user_id", 1),
            payload_str(payload, "mode"),
        ),
        "local_serve.api_evaluate_row_owner" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            let owner = payload_i64(payload, "owner", 0);
            Ok(api::evaluate_row_owner(record, owner))
        }
        "local_serve.api_instance_id_for_plan" => {
            let empty = empty_obj();
            let plan_val = payload.get("plan").unwrap_or(&empty);
            Ok(api::instance_id_for_plan(plan_val))
        }
        "local_serve.api_build_planned_record" => {
            let empty = empty_obj();
            let plan_val = payload.get("plan").unwrap_or(&empty);
            let instance_id = payload_str(payload, "instance_id");
            let owner = payload_i64(payload, "owner_user_id", 0);
            let tenant_id = payload_str(payload, "tenant_id");
            let existing = payload.get("existing").filter(|v| !v.is_null());
            Ok(api::build_planned_record(
                plan_val,
                instance_id,
                owner,
                tenant_id,
                existing,
            ))
        }
        "local_serve.api_reconcile_deployment_status" => {
            let empty = empty_obj();
            let status = payload.get("status").unwrap_or(&empty);
            let inflight = payload_bool(payload, "inflight", false);
            Ok(api::reconcile_deployment_status(status, inflight))
        }
        "local_serve.api_list_deployments_response" => {
            let empty_arr = Value::Array(Vec::new());
            let instances = payload.get("instances").unwrap_or(&empty_arr);
            Ok(api::list_deployments_response(instances))
        }

        // ── store ────────────────────────────────────────────────────
        "local_serve.store_list_instances" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            Ok(store::list_instances(state))
        }
        "local_serve.store_get_instance" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            Ok(store::get_instance(
                state,
                payload_str(payload, "instance_id"),
            ))
        }
        "local_serve.store_upsert_instance" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let now = payload_f64(payload, "now", 0.0);
            Ok(store::upsert_instance(state, record, now))
        }
        "local_serve.store_update_fields" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            let empty = empty_obj();
            let fields = payload.get("fields").unwrap_or(&empty);
            let now = payload_f64(payload, "now", 0.0);
            Ok(store::update_fields(
                state,
                payload_str(payload, "instance_id"),
                fields,
                now,
            ))
        }
        "local_serve.store_remove_instance" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            Ok(store::remove_instance(
                state,
                payload_str(payload, "instance_id"),
            ))
        }

        // ── register ─────────────────────────────────────────────────
        "local_serve.register_provider_id" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            Ok(Value::String(register::provider_id_for_record(record)?))
        }
        "local_serve.register_prepare" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            Ok(register::register_prepare(record))
        }
        "local_serve.register_upsert_plan" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            let models_count = payload_u64(payload, "models_count", 0) as usize;
            register::register_upsert_plan(record, models_count)
        }
        "local_serve.register_result" => Ok(register::register_result(
            payload_str(payload, "provider_id"),
            payload_u64(payload, "n_models", 0) as usize,
            payload_str(payload, "effective_url"),
            payload
                .get("model_routing_revision")
                .unwrap_or(&Value::Null),
            payload_bool(payload, "changed", false),
        )),
        "local_serve.unregister_plan" => {
            let empty = empty_obj();
            let record = payload.get("record").unwrap_or(&empty);
            register::unregister_plan(record)
        }
        "local_serve.unregister_result" => Ok(register::unregister_result(
            payload_bool(payload, "changed", false),
            payload_str(payload, "provider_id"),
            payload
                .get("model_routing_revision")
                .unwrap_or(&Value::Null),
        )),

        _ => Err(RpcError::value_error(format!(
            "unknown local_serve op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dispatch_smoke_and_unknown_op() {
        let mut st = LocalServeState;
        let pc = dispatch(&mut st, "local_serve.plan_constants", &json!({})).unwrap();
        assert_eq!(pc["MANAGED_PORT_BASE"], 18100);
        assert!(pc["ENGINE_SPECS"]["vllm"].is_object());

        let td = dispatch(&mut st, "local_serve.tool_defs", &json!({})).unwrap();
        assert_eq!(td["tools"].as_array().unwrap().len(), 7);

        let cat = dispatch(&mut st, "local_serve.catalog_data", &json!({})).unwrap();
        assert_eq!(cat["LOCAL_MODEL_CATALOG"].as_array().unwrap().len(), 15);

        let err = dispatch(&mut st, "local_serve.does_not_exist", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
