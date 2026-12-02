#![forbid(unsafe_code)]
//! Pure-Rust implementations for heavy pure-logic repository `scripts/`.

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub mod audit_tests;
pub mod check_architecture;
pub mod check_helm_render;
pub mod code_structure_metrics;
pub mod cost_latency_spine;
pub mod db_performance_catalog;
pub mod engine_certification;
pub mod git_hygiene;
pub mod golden_documents;
pub mod harness_metrics;
pub mod migrate_sql;
pub mod rootless_terminal_bench_21;
pub mod rust_phase_gate;
pub mod tofudb_bench;
pub mod tofudb_charter_assess;
pub mod tofudb_migrate;
pub mod tofudb_perf_compare;
pub mod tofudb_profile_report;
pub mod translate_i18n_locales;

pub const OPS: &[&str] = &[
    "scripts.audit_tests",
    "scripts.check_architecture",
    "scripts.code_structure_metrics",
    "scripts.git_hygiene",
    "scripts.translate_i18n_locales",
    "scripts.harness_metrics",
    "scripts.cost_latency_spine",
    "scripts.golden_documents",
    "scripts.check_helm_render",
    "scripts.migrate_sql",
    "scripts.tofudb_migrate",
    "scripts.tofudb_charter_assess",
    "scripts.engine_certification",
    "scripts.db_performance_catalog",
    "scripts.tofudb_profile_report",
    "scripts.rootless_terminal_bench_21",
    "scripts.rust_phase_gate",
    "scripts.tofudb_perf_compare",
    "scripts.tofudb_bench",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    if let Some(sub) = op.strip_prefix("audit_tests.") {
        return audit_tests::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("check_architecture.") {
        return check_architecture::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("code_structure_metrics.") {
        return code_structure_metrics::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("git_hygiene.") {
        return git_hygiene::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("translate_i18n_locales.") {
        return translate_i18n_locales::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("harness_metrics.") {
        return harness_metrics::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("cost_latency_spine.") {
        return cost_latency_spine::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("golden_documents.") {
        return golden_documents::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("check_helm_render.") {
        return check_helm_render::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("migrate_sql.") {
        return migrate_sql::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("tofudb_migrate.") {
        return tofudb_migrate::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("tofudb_charter_assess.") {
        return tofudb_charter_assess::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("engine_certification.") {
        return engine_certification::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("db_performance_catalog.") {
        return db_performance_catalog::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("tofudb_profile_report.") {
        return tofudb_profile_report::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("rootless_terminal_bench_21.") {
        return rootless_terminal_bench_21::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("rust_phase_gate.") {
        return rust_phase_gate::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("tofudb_perf_compare.") {
        return tofudb_perf_compare::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("tofudb_bench.") {
        return tofudb_bench::dispatch(sub, payload);
    }
    Err(RpcError::value_error(format!("unknown scripts op: {op}")))
}
