//! Constants derived from the machine contracts, never restated by hand.
//!
//! The JSON sources are embedded at compile time. The tests compare client
//! derivations with the native authority's Rust wire and operation metadata.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::Value;

const STORAGE_V2: &str = include_str!("../../../contracts/storage_v2.json");
const STORAGE_OPERATIONS: &str = include_str!("../../../contracts/storage_operations_v1.json");
const WORKER_CONTROL: &str = include_str!("../../../contracts/worker_control_v1.json");
const CONVERSATION_CONTROL: &str = include_str!("../../../contracts/conversation_control_v1.json");
const CHECKPOINT_CONTROL: &str =
    include_str!("../../../contracts/native_checkpoint_control_v1.schema.json");
const EXECUTION_IDENTITY: &str =
    include_str!("../../../contracts/conversation_execution_identity_v1.json");
const WORKER_JOB_LIFECYCLE: &str = include_str!("../../../contracts/worker_job_lifecycle_v1.json");
const TOOL_RESULT_QUERY: &str = include_str!("../../../contracts/tool_result_query_v1.json");

pub(crate) fn router_namespaces() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    &CONTRACT.get_or_init(|| {
        serde_json::from_str::<Value>(include_str!("../../../contracts/router_v1.schema.json"))
            .expect("Router storage contract")
    })["namespaces"]
}

pub(crate) fn project_coordination() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_coordination_v1.schema.json"
        ))
        .expect("Project coordination contract")
    })
}

pub(crate) fn project_shared_files_namespace() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    &CONTRACT.get_or_init(|| {
        serde_json::from_str::<Value>(include_str!(
            "../../../contracts/project_shared_files_v1.schema.json"
        ))
        .expect("Project shared files contract")
    })["namespace"]
}

pub(crate) fn research_budget() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/research_model_budget_v1.schema.json"
        ))
        .expect("Research budget contract")
    })
}

pub(crate) fn research_publication() -> &'static Value {
    &research_budget()["x-tofu-publication"]
}

pub(crate) fn desktop_device_policy_namespace() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    &CONTRACT.get_or_init(|| {
        serde_json::from_str::<Value>(include_str!(
            "../../../contracts/device_routing_v1.schema.json"
        ))
        .expect("Device routing contract")
    })["x-namespace"]
}

pub(crate) fn resource_fabric_records() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    &CONTRACT.get_or_init(|| {
        serde_json::from_str::<Value>(include_str!(
            "../../../contracts/resource_fabric_v1.schema.json"
        ))
        .expect("Resource Fabric contract")
    })["x-tofu-storage-records"]
}

/// One bounded-progress rule (`applicationSemantics.boundedProgressOperations`).
#[derive(Clone, Debug)]
pub struct BoundedProgress {
    pub request_limit_field: String,
    pub default_limit: i64,
    pub maximum_limit: i64,
    pub result_count_field: String,
    pub native_maximum_limit: i64,
}

/// One notification topic (`applicationSemantics.notificationTopics`).
#[derive(Clone, Debug)]
pub struct NotificationTopic {
    pub contract: String,
    pub key_field: String,
    pub sequence_field: String,
}

/// The kind an operation declares in the catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationKind {
    Query,
    Command,
    Maintenance,
}

/// One catalogued operation the application may issue.
#[derive(Clone, Debug)]
pub struct CatalogOperation {
    pub name: String,
    pub kind: OperationKind,
    pub receipt_required: bool,
}

pub struct Contract {
    pub owner_omitted_operations: BTreeSet<String>,
    pub bounded_progress_operations: BTreeMap<String, BoundedProgress>,
    pub notification_topics: BTreeMap<String, NotificationTopic>,
    pub committed_events_contract: String,
    pub commit_notice_contract: String,
    pub max_commit_notice_keys: usize,
    pub max_commit_notice_key_bytes: usize,
    pub storage_schema_version: u32,
    pub worker_watch_operation: String,
    pub conversation_watch_operation: String,
    pub checkpoint_format: String,
    pub checkpoint_transport_format: String,
    pub checkpoint_capabilities_operation: String,
    pub checkpoint_control_operation: String,
    pub checkpoint_operations: Vec<String>,
    pub private_conversation_setting_keys: BTreeSet<String>,
    pub error_codes: BTreeSet<String>,
    /// The application catalog (`storage_operations_v1.json`) plus the
    /// authenticated control operations (`storage_v2.json`), which the
    /// catalog excludes by contract.
    pub operations: BTreeMap<String, CatalogOperation>,
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("checked-in contract is JSON")
}

fn text(value: &Value) -> String {
    value.as_str().expect("contract string").to_owned()
}

fn integer(value: &Value) -> i64 {
    value.as_i64().expect("contract integer")
}

/// `packages/tofu-core-rs/src` (the stable taxonomy) plus
/// the tool-result query failures it derives from its contract.
const STABLE_ERROR_CODES: &[&str] = &[
    "database_not_found",
    "database_invalid_payload",
    "database_unsupported",
    "database_busy",
    "database_unavailable",
    "database_timeout",
    "database_resource_exhausted",
    "database_conflict",
    "database_forbidden",
    "turn_projection_stale",
    "turn_in_progress",
    "turn_parent_invalid",
    "turn_lane_advanced",
    "turn_superseded_by_human",
    "turn_later_turns_unacknowledged",
    "turn_later_turns_changed",
    "conversation_authority_conflict",
    "database_integrity",
    "unknown_operation",
    "storage_payload_too_large",
    "database_protocol_error",
    "database_internal",
    "plugin_storage_incompatible",
];

fn build() -> Contract {
    let storage_v2 = parse(STORAGE_V2);
    let semantics = &storage_v2["applicationSemantics"];
    let committed = &storage_v2["committedEvents"];
    let owner_omitted_operations = semantics["ownerOmittedOperations"]
        .as_array()
        .expect("ownerOmittedOperations")
        .iter()
        .map(text)
        .collect();
    let bounded_progress_operations = semantics["boundedProgressOperations"]
        .as_object()
        .expect("boundedProgressOperations")
        .iter()
        .map(|(name, rule)| {
            (
                name.clone(),
                BoundedProgress {
                    request_limit_field: text(&rule["requestLimitField"]),
                    default_limit: integer(&rule["defaultLimit"]),
                    maximum_limit: integer(&rule["maximumLimit"]),
                    result_count_field: text(&rule["resultCountField"]),
                    native_maximum_limit: integer(&rule["nativeMaximumLimit"]),
                },
            )
        })
        .collect();
    let notification_topics = semantics["notificationTopics"]
        .as_object()
        .expect("notificationTopics")
        .iter()
        .map(|(name, rule)| {
            (
                name.clone(),
                NotificationTopic {
                    contract: text(&rule["contract"]),
                    key_field: text(&rule["keyField"]),
                    sequence_field: text(&rule["sequenceField"]),
                },
            )
        })
        .collect();

    let catalog = parse(STORAGE_OPERATIONS);
    let mut operations = BTreeMap::new();
    for entry in catalog["operations"]
        .as_array()
        .expect("catalog operations")
    {
        let kind = match entry["kind"].as_str().expect("operation kind") {
            "query" => Some(OperationKind::Query),
            "command" => Some(OperationKind::Command),
            "maintenance" => Some(OperationKind::Maintenance),
            _ => None,
        }
        .expect(
            "embedded storage_operations_v1 operation kind must be query, command, or maintenance",
        );
        let name = text(&entry["name"]);
        operations.insert(
            name.clone(),
            CatalogOperation {
                name,
                kind,
                receipt_required: entry["receiptRequired"].as_bool().unwrap_or(false),
            },
        );
    }
    for (name, entry) in storage_v2["controlOperations"]["operations"]
        .as_object()
        .expect("control operations")
    {
        let kind = match entry["kind"].as_str().expect("control kind") {
            "query" => OperationKind::Query,
            _ => OperationKind::Command,
        };
        operations.insert(
            name.clone(),
            CatalogOperation {
                name: name.clone(),
                kind,
                receipt_required: false,
            },
        );
    }

    let worker_control = parse(WORKER_CONTROL);
    let conversation_control = parse(CONVERSATION_CONTROL);
    let checkpoint = parse(CHECKPOINT_CONTROL);
    let transport = &checkpoint["daemonTransport"];
    let checkpoint_operations = transport["requestSchema"]["properties"]["operation"]["enum"]
        .as_array()
        .expect("checkpoint transport operations")
        .iter()
        .map(text)
        .collect();

    let identity = parse(EXECUTION_IDENTITY);
    let lifecycle = parse(WORKER_JOB_LIFECYCLE);
    let mut private_conversation_setting_keys: BTreeSet<String> = identity["reservedConfigFields"]
        .as_array()
        .expect("reservedConfigFields")
        .iter()
        .map(text)
        .collect();
    private_conversation_setting_keys.insert(text(
        &lifecycle["conversationExecutionWitness"]["configKey"],
    ));
    // packages/tofu-conversation-sync/src private wire slots:
    // the durable declaration and wire-baseline stores have no public contract field.
    private_conversation_setting_keys.insert("_mcpWireDeclarations".to_owned());
    private_conversation_setting_keys.insert("_toolWireBaseline".to_owned());

    let mut error_codes: BTreeSet<String> = STABLE_ERROR_CODES
        .iter()
        .map(|code| (*code).to_owned())
        .collect();
    for failure in parse(TOOL_RESULT_QUERY)["failures"]
        .as_object()
        .expect("tool result failures")
        .values()
    {
        error_codes.insert(text(&failure["storageCode"]));
    }

    Contract {
        owner_omitted_operations,
        bounded_progress_operations,
        notification_topics,
        committed_events_contract: text(&committed["envelopeContract"]),
        commit_notice_contract: text(&committed["noticeContract"]),
        max_commit_notice_keys: integer(&committed["maximumKeysPerTransaction"]) as usize,
        max_commit_notice_key_bytes: integer(&committed["maximumKeyBytes"]) as usize,
        storage_schema_version: integer(&catalog["sourceSchemaVersion"]) as u32,
        worker_watch_operation: text(&worker_control["operation"]),
        conversation_watch_operation: text(&conversation_control["operation"]),
        checkpoint_format: text(&checkpoint["$id"]),
        checkpoint_transport_format: text(&transport["format"]),
        checkpoint_capabilities_operation: text(&transport["capabilitiesOperation"]),
        checkpoint_control_operation: text(&transport["controlOperation"]),
        checkpoint_operations,
        private_conversation_setting_keys,
        error_codes,
        operations,
    }
}

pub fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(build)
}

/// Owner-scoped native paper build task records.
pub use tofu_contracts::paper_build_viewer::TASK_NAMESPACE as PAPER_BUILD_TASK_NAMESPACE;

/// Owner-scoped durable paper pipeline task records (report/qa/translate/deepen/podcast/video/recommend).
pub const PAPER_PIPELINE_TASK_NAMESPACE: &str = "paper.pipeline.task.v1";

/// Owner-scoped durable translation task records.
pub const TRANSLATE_TASK_NAMESPACE: &str = "translate.task.v1";

/// Owner-scoped durable translation usage records.
pub const TRANSLATION_USAGE_RECORD_NAMESPACE: &str = "translation_usage_v1";

/// Owner-scoped durable daily report job status records.
pub const DAILY_REPORT_JOB_NAMESPACE: &str = "daily_report.job.v1";

/// Owner-scoped durable VLM PDF parse task metadata records.
pub const PAPER_VLM_TASK_NAMESPACE: &str = "paper.vlm_task.v1";

/// Owner-scoped durable DDL submission campaign records (`paper.submission_campaign.v1`).
pub const PAPER_SUBMISSION_CAMPAIGN_NAMESPACE: &str = "paper.submission_campaign.v1";

/// Owner-scoped revocable public deliverable share links (`network/public_page`).
pub const PUBLIC_PAGES_NAMESPACE: &str = "resource_public_page_v1";

pub const ENVIRONMENT_GET: &str = "plugin.tofu.environments.get";
pub const ENVIRONMENT_PUT: &str = "plugin.tofu.environments.put";

/// Original v1 manifest for durable environment operation checkpoints.
pub fn environment_operations_manifest() -> &'static serde_json::Value {
    static MANIFEST: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
    MANIFEST.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/environment_operations_storage_v1.json"
        ))
        .expect("environment operation storage manifest")
    })
}

pub const TRADING_MANIFEST_GET: &str = "plugin.manifest.get";
pub const TRADING_GET: &str = "plugin.tofu.trading.get_row";
pub const TRADING_LIST: &str = "plugin.tofu.trading.list_rows";
pub const TRADING_PUT: &str = "plugin.tofu.trading.put_row";
pub const TRADING_BATCH: &str = "plugin.tofu.trading.mutate_rows";

fn trading_storage_contract() -> &'static serde_json::Value {
    static CONTRACT: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/trading_storage_v1.json"))
            .expect("trading storage manifest")
    })
}

pub fn trading_storage_manifest() -> &'static serde_json::Value {
    &trading_storage_contract()["manifest"]
}

/// Read-only public market rows archived by the retired trading importer.
pub struct TradingMarketArchive {
    pub table: &'static str,
    pub owner: u64,
    key_prefix: String,
}

pub fn trading_market_archive() -> &'static TradingMarketArchive {
    static ARCHIVE: std::sync::OnceLock<TradingMarketArchive> = std::sync::OnceLock::new();
    ARCHIVE.get_or_init(|| {
        let archive = &trading_storage_contract()["marketArchive"];
        let table = archive["table"].as_str().expect("market archive table");
        let owner = archive["ownerUserId"]
            .as_u64()
            .expect("market archive owner");
        TradingMarketArchive {
            table,
            owner,
            key_prefix: format!("row|{table}|{owner:020}|"),
        }
    })
}

impl TradingMarketArchive {
    pub fn row_key(&self, symbol: &str, date: &str) -> Option<String> {
        pack_trading_row_key(&self.key_prefix, &serde_json::to_vec(&[symbol, date]).ok()?)
    }

    /// The retired importer stored the SQLite primary key, a signed row ID.
    pub fn legacy_id_key(&self, id: i64) -> Option<String> {
        pack_trading_row_key(&self.key_prefix, &serde_json::to_vec(&[id]).ok()?)
    }

    pub(crate) fn legacy_id_prefixes(&self) -> [String; 2] {
        // A base64url-encoded JSON integer tuple starts with Wz for a digit
        // after '[' and Wy0 for '-' followed by a digit.
        [
            format!("{}Wz", self.key_prefix),
            format!("{}Wy0", self.key_prefix),
        ]
    }

    /// The archive key packs a JSON [symbol, date] tuple. Encode only its
    /// complete Base64 groups through the end of the symbol, so the prefix
    /// covers all dated keys for exactly this symbol.
    pub fn symbol_prefix(&self, symbol: &str) -> Option<String> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        if symbol.is_empty() || symbol.chars().any(char::is_whitespace) {
            return None;
        }
        let check = self.row_key(symbol, "2000-01-01")?;
        let tuple = serde_json::to_vec(&[symbol, ""]).ok()?;
        // Remove the second empty string and closing array delimiter, leaving
        // the open date string. Every packed key for this symbol begins here.
        let prefix_len = tuple.len().checked_sub(2)?;
        let complete_bytes = prefix_len - prefix_len % 3;
        let prefix = format!(
            "{}{}",
            self.key_prefix,
            URL_SAFE_NO_PAD.encode(&tuple[..complete_bytes])
        );
        check.starts_with(&prefix).then_some(prefix)
    }

    pub(crate) fn contains_key_prefix(&self, prefix: &str) -> bool {
        prefix.len() <= 512
            && prefix
                .strip_prefix(&self.key_prefix)
                .is_some_and(is_trading_key_suffix)
    }
}

/// The legacy coverage datasets use signed SQLite row IDs.
pub fn trading_coverage_key(
    dataset: &tofu_contracts::trading_market_coverage::Dataset,
    id: i64,
) -> Option<String> {
    pack_trading_row_key(&dataset.prefix(), &serde_json::to_vec(&[id]).ok()?)
}

pub fn trading_list_limit() -> usize {
    trading_storage_manifest()["operations"]
        .as_array()
        .and_then(|operations| {
            operations
                .iter()
                .find(|operation| operation["name"] == "list_rows")
        })
        .and_then(|operation| operation["limit_max"].as_u64())
        .and_then(|limit| usize::try_from(limit).ok())
        .expect("trading list limit")
}

fn is_trading_key_suffix(encoded: &str) -> bool {
    !encoded.is_empty()
        && encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The original ordered columns and primary key for one owner-scoped table.
pub struct TradingTable {
    pub columns: &'static [serde_json::Value],
    pub primary_key: &'static [serde_json::Value],
}

pub fn trading_owned_table(table: &str) -> Option<TradingTable> {
    for declaration in trading_storage_contract()["ownedRuntimeTables"].as_array()? {
        if declaration["table"] == table {
            return Some(TradingTable {
                columns: declaration["columns"].as_array()?,
                primary_key: declaration["primaryKey"].as_array()?,
            });
        }
    }
    if !trading_storage_contract()["ownerScopedTables"]
        .as_array()?
        .iter()
        .any(|name| name == table)
    {
        return None;
    }
    let operation = trading_storage_manifest()["operations"]
        .as_array()?
        .iter()
        .find(|operation| operation["legacy_table"] == table)?;
    Some(TradingTable {
        columns: operation["legacy_columns"].as_array()?,
        primary_key: operation["legacy_order_by"].as_array()?,
    })
}

pub fn trading_owner_prefix(owner: u64, table: &str) -> Option<String> {
    trading_owned_table(table)?;
    (owner > 0).then(|| format!("row|{table}|{owner:020}|"))
}

pub fn trading_key_in_owner_scope(owner: u64, key: &str) -> bool {
    let Some((table, _)) = key
        .strip_prefix("row|")
        .and_then(|rest| rest.split_once('|'))
    else {
        return false;
    };
    trading_owner_prefix(owner, table)
        .and_then(|prefix| key.strip_prefix(&prefix))
        .is_some_and(is_trading_key_suffix)
}

pub fn canonical_trading_run_id(raw: &str) -> Option<String> {
    uuid::Uuid::parse_str(raw).ok().map(|id| id.to_string())
}

/// The composite day receipts of exactly one canonical run. The JSON prefix
/// ends at a base64 group boundary, so seeking it matches every run day key.
pub fn trading_replay_step_prefix(owner: u64, run: &str) -> Option<String> {
    if canonical_trading_run_id(run)?.as_str() != run {
        return None;
    }
    let scope = trading_owner_prefix(owner, tofu_contracts::trading_replay_read::STEP_TABLE)?;
    let tuple_prefix = format!("[\"{run}\"");
    debug_assert_eq!(tuple_prefix.len() % 3, 0);
    pack_trading_row_key(&scope, tuple_prefix.as_bytes())
}

/// Encode the original versioned trading row identity.
pub fn trading_row_key(owner: u64, table: &str, primary: &[serde_json::Value]) -> Option<String> {
    let prefix = trading_owner_prefix(owner, table)?;
    let fields = trading_owned_table(table)?.primary_key;
    if primary.len() != fields.len()
        || primary
            .iter()
            .any(|value| !value.is_string() && !value.is_i64())
    {
        return None;
    }
    pack_trading_row_key(&prefix, &serde_json::to_vec(primary).ok()?)
}

fn pack_trading_row_key(prefix: &str, packed: &[u8]) -> Option<String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let key = format!("{prefix}{}", URL_SAFE_NO_PAD.encode(packed));
    // Retained plugin manifest primary key limit.
    (key.len() <= 512).then_some(key)
}

#[cfg(test)]
#[path = "../../tofu-db/src/generated_worker_control.rs"]
mod native_worker_control;

#[cfg(test)]
#[path = "../../tofu-db/src/generated_checkpoint_transport.rs"]
mod native_checkpoint;

#[cfg(test)]
mod contract_tests {
    use super::*;
    use tofu_contracts::generated_storage_operations::{
        StorageOperationKind, STORAGE_OPERATIONS as NATIVE_OPERATIONS, STORAGE_SCHEMA_VERSION,
    };
    use tofu_contracts::generated_storage_v2 as native_wire;

    #[test]
    fn storage_wire_derivations_match_the_native_authority() {
        let contract = contract();
        assert_eq!(
            contract.max_commit_notice_keys,
            native_wire::MAX_COMMIT_NOTICE_KEYS
        );
        assert_eq!(
            contract.max_commit_notice_key_bytes,
            native_wire::MAX_COMMIT_NOTICE_KEY_BYTES
        );
        assert_eq!(
            contract.committed_events_contract,
            native_wire::COMMITTED_EVENTS_CONTRACT
        );
        assert_eq!(
            contract.commit_notice_contract,
            native_wire::COMMIT_NOTICE_CONTRACT
        );
        assert_eq!(contract.storage_schema_version, STORAGE_SCHEMA_VERSION);
        assert_eq!(
            contract.worker_watch_operation,
            native_worker_control::WATCH_OPERATION
        );
        assert_eq!(
            parse(WORKER_CONTROL)["format"],
            native_worker_control::FORMAT
        );
        assert_eq!(
            contract.conversation_watch_operation,
            native_worker_control::CONVERSATION_WATCH_OPERATION
        );
        assert_eq!(
            parse(CONVERSATION_CONTROL)["format"],
            native_worker_control::CONVERSATION_FORMAT
        );
        assert_eq!(
            contract.checkpoint_transport_format,
            native_checkpoint::FORMAT
        );
        assert_eq!(
            contract.checkpoint_capabilities_operation,
            native_checkpoint::CAPABILITIES
        );
        assert_eq!(
            contract.checkpoint_control_operation,
            native_checkpoint::CONTROL
        );

        let checkpoint = parse(CHECKPOINT_CONTROL);
        let mut operations = BTreeSet::new();
        for operation in &contract.checkpoint_operations {
            assert!(operations.insert(operation), "duplicate {operation}");
            assert_eq!(
                checkpoint["$defs"][operation]["properties"]["format"]["const"],
                contract.checkpoint_format,
                "{operation}"
            );
        }
    }

    #[test]
    fn application_catalog_matches_native_operation_metadata() {
        let contract = contract();
        assert_eq!(contract.operations.len(), NATIVE_OPERATIONS.len() + 3);
        for native in NATIVE_OPERATIONS {
            let application = &contract.operations[native.name];
            let kind = match native.kind {
                StorageOperationKind::Query => OperationKind::Query,
                StorageOperationKind::Command => OperationKind::Command,
                StorageOperationKind::Maintenance => OperationKind::Maintenance,
            };
            assert_eq!(application.kind, kind, "{}", native.name);
            assert_eq!(
                application.receipt_required, native.receipt_required,
                "{}",
                native.name
            );
        }
        assert_eq!(
            NATIVE_OPERATIONS.len(),
            parse(STORAGE_OPERATIONS)["operationCount"]
                .as_u64()
                .unwrap() as usize
        );
        for name in ["system.health", "system.metrics", "system.backup"] {
            assert!(contract.operations.contains_key(name));
        }
    }
}
