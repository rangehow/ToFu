//! Record one owned manual holding and its purchase journal entry atomically.

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, ReadError, PLUGIN_INCOMPATIBLE,
};
use super::{
    http_idempotency_command_id, now_millis, parse_json_body, v4_bad_request, v4_json_response,
    v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{HeaderMap, Method, Response, StatusCode};
use serde::Serialize;
use serde_json::{json, Map, Number};
use sha2::{Digest, Sha256};
use tofu_storage_client::contract::{
    trading_row_key, trading_storage_manifest, TRADING_BATCH, TRADING_GET,
};

const PATH: &str = "/api/v4/trading/holdings";
const HOLDINGS: &str = "trading_holdings";
const TRANSACTIONS: &str = "trading_transactions";
const RECEIPTS: &str = "trading_holding_add_receipts";

#[derive(Serialize)]
struct NewHolding {
    symbol: String,
    asset_name: String,
    shares: f64,
    buy_price: f64,
    buy_date: String,
    note: String,
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == PATH
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !claims_mutation(method, path) {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let Some((holding, amount)) = read_input(headers, body) else {
        return Some(v4_bad_request(
            method,
            "Invalid holding symbol, quantity or purchase price",
            path,
            request_id,
        ));
    };
    let owner_id = i64::try_from(owner).expect("HTTP trading owner is an authenticated i64");
    let command_id = http_idempotency_command_id(
        "trading.holding.add",
        owner_id,
        "portfolio",
        headers,
        request_id,
    );
    Some(
        match add_holding(routes, owner, &command_id, holding, amount).await {
            Ok(holding) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({"holding_id":holding}),
                request_id,
            ),
            Err(ReadError::Storage(problem)) => {
                v4_storage_problem(method, &problem, path, request_id, true)
            }
            Err(ReadError::InvalidReceipt) => v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "trading_holding_write_integrity",
                "The trading holding write or its retained receipt is invalid",
                path,
                request_id,
            ),
        },
    )
}

fn read_input(headers: &HeaderMap, body: &[u8]) -> Option<(NewHolding, Number)> {
    let fields = [
        "symbol",
        "asset_name",
        "shares",
        "buy_price",
        "buy_date",
        "note",
    ];
    let data = parse_json_body(body, headers, false, true, Some(&fields)).ok()?;
    let symbol = data.get("symbol")?.as_str()?.trim();
    if symbol.is_empty() || symbol.chars().any(char::is_whitespace) {
        return None;
    }
    let text = |field| match data.get(field) {
        Some(value) => value.as_str().map(str::to_owned),
        None => Some(String::new()),
    };
    let number = |field| match data.get(field) {
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0),
        None => Some(0.0),
    };
    let holding = NewHolding {
        symbol: symbol.into(),
        asset_name: text("asset_name")?,
        shares: number("shares")?,
        buy_price: number("buy_price")?,
        buy_date: text("buy_date")?,
        note: text("note")?,
    };
    // The legacy journal records the binary product rounded to two decimal places.
    let amount = format!("{:.2}", holding.shares * holding.buy_price)
        .parse()
        .ok()?;
    Some((holding, Number::from_f64(amount)?))
}

async fn add_holding(
    routes: &NativeRoutes,
    owner: u64,
    command: &str,
    holding: NewHolding,
    amount: Number,
) -> Result<String, ReadError> {
    let id = scoped_id(command, HOLDINGS);
    let transaction = scoped_id(command, TRANSACTIONS);
    let input = serde_json::to_vec(&holding).map_err(|_| ReadError::InvalidReceipt)?;
    let digest = format!("{:x}", Sha256::digest(&input));
    let holding_key =
        trading_row_key(owner, HOLDINGS, &[json!(id)]).ok_or(ReadError::InvalidReceipt)?;
    let transaction_key = trading_row_key(owner, TRANSACTIONS, &[json!(transaction)])
        .ok_or(ReadError::InvalidReceipt)?;
    let receipt_key =
        trading_row_key(owner, RECEIPTS, &[json!(command)]).ok_or(ReadError::InvalidReceipt)?;
    if let Some(accepted) = read_accepted(routes, owner, &receipt_key, command, &digest, id).await?
    {
        return Ok(accepted);
    }
    let now = now_millis();
    let text_id = id.to_string();
    let rows = [
        (
            HOLDINGS,
            &holding_key,
            json!({
                "id":id,"user_id":owner,"symbol":holding.symbol,"asset_name":holding.asset_name,
                "shares":holding.shares,"buy_price":holding.buy_price,"buy_date":holding.buy_date,
                "note":holding.note,"created_at":now,"updated_at":now,
            }),
        ),
        (
            TRANSACTIONS,
            &transaction_key,
            json!({
                "id":transaction,"user_id":owner,"symbol":holding.symbol,"asset_name":holding.asset_name,
                "type":"buy","shares":holding.shares,"price":holding.buy_price,"amount":amount,
                "note":holding.note,"tx_date":holding.buy_date,"created_at":now,
            }),
        ),
        (
            RECEIPTS,
            &receipt_key,
            json!({"request_id":command,"input_digest":digest,"holding_id":text_id}),
        ),
    ];
    let mutations: Vec<_> = rows.into_iter().map(|(table,key,row)| json!({
        "action":"put","expected_version":0,
        "document":{"key":key,"logical_table":table,"owner_user_id":owner,"row":row,"source":"runtime","schema_version":1},
    })).collect();
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("mutations".into(), json!(mutations)),
    ]);
    let outcome = routes
        .command(TRADING_BATCH, payload, Some(command.to_owned()))
        .await;
    match outcome {
        Ok(batch) => {
            let results = batch["results"]
                .as_array()
                .ok_or(ReadError::InvalidReceipt)?;
            let keys = [&holding_key, &transaction_key, &receipt_key];
            if results.len() != keys.len()
                || results
                    .iter()
                    .zip(keys)
                    .any(|(row, key)| row["key"] != *key || row["version"] != 1)
            {
                return Err(ReadError::InvalidReceipt);
            }
            Ok(text_id)
        }
        Err(error) => read_accepted(routes, owner, &receipt_key, command, &digest, id)
            .await?
            .ok_or(error.into()),
    }
}

fn scoped_id(command: &str, table: &str) -> i64 {
    let mut digest = Sha256::new();
    digest.update(table.as_bytes());
    digest.update(b"\0");
    digest.update(command.as_bytes());
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&digest.finalize()[..8]);
    (i64::from_be_bytes(bytes) & i64::MAX).max(1)
}

async fn read_accepted(
    routes: &NativeRoutes,
    owner: u64,
    key: &str,
    command: &str,
    digest: &str,
    id: i64,
) -> Result<Option<String>, ReadError> {
    let query = Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]);
    let receipt = match routes.query(TRADING_GET, query).await {
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            let manifest = trading_storage_manifest();
            let request = Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("manifest".into(), manifest.clone()),
            ]);
            let registered = routes
                .command(
                    "plugin.register",
                    request,
                    Some(format!("trading-manifest-holding:{owner}")),
                )
                .await?;
            if registered["namespace"] != manifest["namespace"]
                || registered["version"] != manifest["version"]
            {
                return Err(ReadError::InvalidReceipt);
            }
            return Ok(None);
        }
        result => result?,
    };
    if receipt.is_null() {
        return Ok(None);
    }
    let row = retained_row(&receipt, owner, RECEIPTS, key).ok_or(ReadError::InvalidReceipt)?;
    let id = id.to_string();
    if row["request_id"] != command || row["holding_id"] != id || !row["input_digest"].is_string() {
        return Err(ReadError::InvalidReceipt);
    }
    if row["input_digest"] != digest {
        return Err(RouteStorageError::new(
            "database_conflict",
            "Holding request already has a different input",
            false,
            None,
            None,
        )
        .into());
    }
    Ok(Some(id))
}
