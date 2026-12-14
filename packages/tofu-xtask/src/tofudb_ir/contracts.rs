use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::json::{field, integer, object, string, Object};

use super::validate::{
    validate_automation_runtime, validate_ir, validate_paper, validate_search, validate_worker,
};

pub const CONTRACT: &str = "contracts/tofudb_ir_v1.json";
pub const CATALOG_CONTRACT: &str = "contracts/storage_operations_v1.json";
pub const SEARCH_CONTRACT: &str = "contracts/conversation_search_v2.json";
pub const WORKER_CONTRACT: &str = "contracts/worker_job_lifecycle_v1.json";
pub const PAPER_CONTRACT: &str = "contracts/paper_build_v1.schema.json";
pub const AUTOMATION_CONTRACT: &str = "contracts/automation_v1.schema.json";
pub const AUTOMATION_STORAGE_CONTRACT: &str = "contracts/automation_storage_v1.schema.json";
pub const AUTOMATION_ACTIONS_CONTRACT: &str = "contracts/automation_actions_v1.json";
pub const AUTOMATION_SKILL_SOURCES_CONTRACT: &str = "contracts/automation_skill_sources_v1.json";

pub const PAPER_OUTPUT: &str = "packages/tofu-db/src/generated_paper_build.rs";
pub const IR_OUTPUT: &str = "packages/tofu-db/src/generated_tofudb_ir.rs";
pub const SEARCH_OUTPUT: &str = "packages/tofu-db/src/generated_conversation_search.rs";
pub const CLOCK_OUTPUT: &str =
    "lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h";

pub(super) const RECEIPT_NAMES: [(&str, &str); 2] = [
    (
        "RECEIPT_COMPRESSION_THRESHOLD_BYTES",
        "compressionThresholdBytes",
    ),
    ("MAX_INLINE_RECEIPT_BYTES", "maximumInlineBytes"),
];

pub struct LoadedContracts {
    pub(super) ir: Value,
    pub(super) catalog: Value,
    pub(super) search: Value,
    pub(super) worker: Value,
    pub(super) paper: Value,
    pub(super) automation: Value,
    pub(super) automation_storage: Value,
    pub(super) automation_actions: Value,
    pub(super) automation_skill_sources: Value,
}

pub(super) fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

pub(super) fn positive_i64(value: &Value) -> Option<i64> {
    value.as_i64().filter(|n| *n > 0)
}

pub(super) fn read_json_file(root: &Path, relative: &str) -> Result<Value, String> {
    let text =
        fs::read_to_string(root.join(relative)).map_err(|error| format!("{relative}: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("{relative}: {error}"))
}

pub fn load_from_dir(root: &Path) -> Result<LoadedContracts, String> {
    let loaded = LoadedContracts {
        ir: read_json_file(root, CONTRACT)?,
        catalog: read_json_file(root, CATALOG_CONTRACT)?,
        search: read_json_file(root, SEARCH_CONTRACT)?,
        worker: read_json_file(root, WORKER_CONTRACT)?,
        paper: read_json_file(root, PAPER_CONTRACT)?,
        automation: read_json_file(root, AUTOMATION_CONTRACT)?,
        automation_storage: read_json_file(root, AUTOMATION_STORAGE_CONTRACT)?,
        automation_actions: read_json_file(root, AUTOMATION_ACTIONS_CONTRACT)?,
        automation_skill_sources: read_json_file(root, AUTOMATION_SKILL_SOURCES_CONTRACT)?,
    };
    validate_all(&loaded)?;
    Ok(loaded)
}

pub(super) fn validate_all(loaded: &LoadedContracts) -> Result<(), String> {
    validate_ir(&loaded.ir, &loaded.catalog)?;
    validate_worker(&loaded.worker)?;
    validate_automation_runtime(&loaded.automation)?;
    validate_search(&loaded.search)?;
    validate_paper(&loaded.paper, &loaded.ir)?;
    Ok(())
}

pub(super) fn index_tables(tables: &[Value]) -> Result<HashMap<&str, &Object>, String> {
    let mut map = HashMap::with_capacity(tables.len());
    for entry in tables {
        let obj = object(entry, "logicalTables entry")?;
        let name = string(field(obj, "name", "logicalTables entry")?, "table.name")?;
        map.insert(name, obj);
    }
    Ok(map)
}

pub(super) fn table_ref<'a>(
    tables: &HashMap<&'a str, &'a Object>,
    name: &str,
) -> Result<&'a Object, String> {
    tables
        .get(name)
        .copied()
        .ok_or_else(|| format!("logicalTables missing {name:?}"))
}

pub(super) fn json_str(value: &str) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| format!("encode string literal: {error}"))
}

pub(super) fn push_str(
    lines: &mut Vec<String>,
    name: &str,
    obj: &Object,
    key: &str,
) -> Result<(), String> {
    let val = string(field(obj, key, name)?, name)?;
    lines.push(format!("pub const {name}: &str = {};", json_str(val)?));
    Ok(())
}

pub(super) fn push_int(
    lines: &mut Vec<String>,
    name: &str,
    rust_ty: &str,
    obj: &Object,
    key: &str,
) -> Result<(), String> {
    let num = integer(field(obj, key, name)?, name)?;
    lines.push(format!("pub const {name}: {rust_ty} = {num};"));
    Ok(())
}

pub(super) fn push_f64_int(
    lines: &mut Vec<String>,
    name: &str,
    obj: &Object,
    key: &str,
) -> Result<(), String> {
    let num = integer(field(obj, key, name)?, name)?;
    lines.push(format!("pub const {name}: f64 = {num}.0;"));
    Ok(())
}

pub(super) fn push_str_slice(
    lines: &mut Vec<String>,
    name: &str,
    values: &[Value],
) -> Result<(), String> {
    let mut items = Vec::with_capacity(values.len());
    for v in values {
        items.push(json_str(string(v, name)?)?);
    }
    lines.push(format!(
        "pub const {name}: &[&str] = &[{}];",
        items.join(", ")
    ));
    Ok(())
}
