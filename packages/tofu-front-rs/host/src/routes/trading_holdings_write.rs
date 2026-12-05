//! Owner-scoped holding writes and their immutable acceptance receipts.

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, ReadError, PLUGIN_INCOMPATIBLE,
};
use super::{
    http_idempotency_command_id, now_millis, parse_json_body, v4_bad_request, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{HeaderMap, Method, Response, StatusCode};
use serde::Serialize;
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::utc::{format_utc_iso8601, local_utc_offset_seconds};
use tofu_storage_client::contract::{
    trading_row_key, trading_storage_manifest, TRADING_BATCH, TRADING_GET,
};

const PATH: &str = "/api/v4/trading/holdings";
const HOLDINGS: &str = "trading_holdings";
const TRANSACTIONS: &str = "trading_transactions";
const ADD_RECEIPTS: &str = "trading_holding_add_receipts";
const CHANGE_RECEIPTS: &str = "trading_holding_change_receipts";

#[derive(Serialize)]
struct Position {
    shares: f64,
    buy_price: f64,
    buy_date: String,
    note: String,
}

#[derive(Serialize)]
struct NewHolding {
    symbol: String,
    asset_name: String,
    #[serde(flatten)]
    position: Position,
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::POST && path == PATH)
        || (matches!(*method, Method::PUT | Method::DELETE) && holding_path_part(path).is_some())
}

fn holding_path_part(path: &str) -> Option<&str> {
    let id = path.strip_prefix(PATH)?.strip_prefix('/')?;
    (!id.is_empty() && !id.contains('/') && id != "all").then_some(id)
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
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
    let owner_id = i64::try_from(owner).expect("HTTP trading owner is an authenticated i64");
    let result = if *method == Method::POST {
        let Some((holding, amount)) = read_input(headers, body) else {
            return Some(v4_bad_request(
                method,
                "Invalid holding input",
                path,
                request_id,
            ));
        };
        let command = http_idempotency_command_id(
            "trading.holding.add",
            owner_id,
            "portfolio",
            headers,
            request_id,
        );
        add_holding(routes, owner, &command, holding, amount)
            .await
            .map(Some)
    } else {
        let raw_id = holding_path_part(path).expect("claimed holding path");
        let Some(id) = raw_id
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0 && id.to_string() == raw_id)
        else {
            return Some(v4_bad_request(
                method,
                "Invalid holding identity",
                path,
                request_id,
            ));
        };
        if *method == Method::PUT {
            let Some((position, expected)) = read_edit_input(headers, body) else {
                return Some(v4_bad_request(
                    method,
                    "Invalid holding version or input",
                    path,
                    request_id,
                ));
            };
            let command = http_idempotency_command_id(
                "trading.holding.edit",
                owner_id,
                raw_id,
                headers,
                request_id,
            );
            edit_holding(routes, owner, &command, id, position, expected).await
        } else {
            let Some(expected) = read_remove_query(query) else {
                return Some(v4_bad_request(
                    method,
                    "Invalid holding version",
                    path,
                    request_id,
                ));
            };
            let command = http_idempotency_command_id(
                "trading.holding.remove",
                owner_id,
                raw_id,
                headers,
                request_id,
            );
            remove_holding(routes, owner, &command, id, expected).await
        }
    };
    Some(match result {
        Ok(Some(holding)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"holding_id":holding}),
            request_id,
        ),
        Ok(None) => v4_not_found(method, "Holding not found", path, request_id),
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
    })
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
    let position = read_position(&data)?;
    let amount = journal_amount(position.shares, position.buy_price)?;
    Some((
        NewHolding {
            symbol: symbol.into(),
            asset_name: read_text(&data, "asset_name")?,
            position,
        },
        amount,
    ))
}

fn read_edit_input(headers: &HeaderMap, body: &[u8]) -> Option<(Position, Option<u64>)> {
    let fields = [
        "shares",
        "buy_price",
        "buy_date",
        "note",
        "expected_version",
    ];
    let data = parse_json_body(body, headers, false, true, Some(&fields)).ok()?;
    let expected = match data.get("expected_version") {
        Some(value) => Some(parse_version(value.as_str()?)?),
        None => None,
    };
    let position = read_position(&data)?;
    // An edited position still needs to fit the journal when it is sold.
    journal_amount(position.shares, position.buy_price)?;
    Some((position, expected))
}

fn parse_version(raw: &str) -> Option<u64> {
    let parsed = raw.parse::<u64>().ok()?;
    (parsed > 0 && parsed < u64::MAX && parsed.to_string() == raw).then_some(parsed)
}

fn read_remove_query(query: Option<&str>) -> Option<Option<u64>> {
    let mut expected = None;
    for (field, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if field != "expected_version" || expected.is_some() {
            return None;
        }
        expected = Some(parse_version(&value)?);
    }
    Some(expected)
}

fn read_text(data: &Map<String, Value>, field: &str) -> Option<String> {
    match data.get(field) {
        Some(value) => value.as_str().map(str::to_owned),
        None => Some(String::new()),
    }
}

fn read_position(data: &Map<String, Value>) -> Option<Position> {
    let number = |field| match data.get(field) {
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0),
        None => Some(0.0),
    };
    Some(Position {
        shares: number("shares")?,
        buy_price: number("buy_price")?,
        buy_date: read_text(data, "buy_date")?,
        note: read_text(data, "note")?,
    })
}

fn journal_amount(shares: f64, price: f64) -> Option<Number> {
    // The retained journal records the binary product rounded to two decimal places.
    Number::from_f64(format!("{:.2}", shares * price).parse().ok()?)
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
    let proof = HoldingProof::new(owner, ADD_RECEIPTS, command, id, &holding)?;
    if proof.accepted(routes).await? {
        return Ok(proof.holding_id);
    }
    let holding_key =
        trading_row_key(owner, HOLDINGS, &[json!(id)]).ok_or(ReadError::InvalidReceipt)?;
    let transaction_key = trading_row_key(owner, TRANSACTIONS, &[json!(transaction)])
        .ok_or(ReadError::InvalidReceipt)?;
    let now = now_millis();
    let rows = [
        (
            HOLDINGS,
            &holding_key,
            json!({
                "id":id,"user_id":owner,"symbol":holding.symbol,"asset_name":holding.asset_name,
                "shares":holding.position.shares,"buy_price":holding.position.buy_price,"buy_date":holding.position.buy_date,
                "note":holding.position.note,"created_at":now,"updated_at":now,
            }),
        ),
        (
            TRANSACTIONS,
            &transaction_key,
            json!({
                "id":transaction,"user_id":owner,"symbol":holding.symbol,"asset_name":holding.asset_name,
                "type":"buy","shares":holding.position.shares,"price":holding.position.buy_price,"amount":amount,
                "note":holding.position.note,"tx_date":holding.position.buy_date,"created_at":now,
            }),
        ),
    ];
    let mutations = rows
        .into_iter()
        .map(|(table, key, row)| put_mutation(owner, table, key, row, 0))
        .collect();
    proof.commit(routes, mutations).await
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

struct HoldingProof<'a> {
    owner: u64,
    table: &'static str,
    key: String,
    command: &'a str,
    digest: String,
    holding_id: String,
}

impl<'a> HoldingProof<'a> {
    fn new(
        owner: u64,
        table: &'static str,
        command: &'a str,
        id: i64,
        input: &impl Serialize,
    ) -> Result<Self, ReadError> {
        let key =
            trading_row_key(owner, table, &[json!(command)]).ok_or(ReadError::InvalidReceipt)?;
        let input = serde_json::to_vec(input).map_err(|_| ReadError::InvalidReceipt)?;
        Ok(Self {
            owner,
            table,
            key,
            command,
            digest: format!("{:x}", Sha256::digest(input)),
            holding_id: id.to_string(),
        })
    }

    async fn accepted(&self, routes: &NativeRoutes) -> Result<bool, ReadError> {
        let query = Map::from_iter([
            ("key".into(), json!(self.key)),
            ("user_id".into(), json!(self.owner)),
        ]);
        let receipt = match routes.query(TRADING_GET, query).await {
            Err(error)
                if error.code == PLUGIN_INCOMPATIBLE
                    && manifest_is_missing(routes, self.owner).await? =>
            {
                if self.table == ADD_RECEIPTS {
                    let manifest = trading_storage_manifest();
                    let request = Map::from_iter([
                        ("user_id".into(), json!(self.owner)),
                        ("manifest".into(), manifest.clone()),
                    ]);
                    let registered = routes
                        .command(
                            "plugin.register",
                            request,
                            Some(format!("trading-manifest-holding:{}", self.owner)),
                        )
                        .await?;
                    if registered["namespace"] != manifest["namespace"]
                        || registered["version"] != manifest["version"]
                    {
                        return Err(ReadError::InvalidReceipt);
                    }
                }
                return Ok(false);
            }
            result => result?,
        };
        if receipt.is_null() {
            return Ok(false);
        }
        let row = retained_row(&receipt, self.owner, self.table, &self.key)
            .ok_or(ReadError::InvalidReceipt)?;
        if row["request_id"] != self.command
            || row["holding_id"] != self.holding_id
            || !row["input_digest"].is_string()
        {
            return Err(ReadError::InvalidReceipt);
        }
        if row["input_digest"] != self.digest {
            return Err(RouteStorageError::new(
                "database_conflict",
                "Holding request already has a different input",
                false,
                None,
                None,
            )
            .into());
        }
        Ok(true)
    }

    async fn commit(
        self,
        routes: &NativeRoutes,
        mut mutations: Vec<Value>,
    ) -> Result<String, ReadError> {
        mutations.push(put_mutation(
            self.owner,
            self.table,
            &self.key,
            json!({
                "request_id":self.command, "input_digest":self.digest, "holding_id":self.holding_id,
            }),
            0,
        ));
        let expected_results = mutations
            .iter()
            .map(|mutation| {
                if mutation["action"] == "delete" {
                    return Ok((mutation["key"].clone(), "deleted", json!(true)));
                }
                let version = mutation["expected_version"]
                    .as_u64()
                    .and_then(|version| version.checked_add(1))
                    .ok_or(ReadError::InvalidReceipt)?;
                Ok((
                    mutation["document"]["key"].clone(),
                    "version",
                    json!(version),
                ))
            })
            .collect::<Result<Vec<_>, ReadError>>()?;
        let payload = Map::from_iter([
            ("user_id".into(), json!(self.owner)),
            ("mutations".into(), Value::Array(mutations)),
        ]);
        match routes
            .command(TRADING_BATCH, payload, Some(self.command.to_owned()))
            .await
        {
            Ok(batch) => {
                let results = batch["results"]
                    .as_array()
                    .ok_or(ReadError::InvalidReceipt)?;
                if results.len() != expected_results.len()
                    || results
                        .iter()
                        .zip(expected_results)
                        .any(|(row, (key, field, value))| row["key"] != key || row[field] != value)
                {
                    return Err(ReadError::InvalidReceipt);
                }
            }
            Err(_) if self.accepted(routes).await? => {}
            Err(error) => return Err(error.into()),
        }
        Ok(self.holding_id)
    }
}

fn put_mutation(owner: u64, table: &str, key: &str, row: Value, expected: u64) -> Value {
    json!({
        "action": "put",
        "expected_version": expected,
        "document": {
            "key": key, "logical_table": table, "owner_user_id": owner,
            "row": row, "source": "runtime", "schema_version": 1,
        }
    })
}

async fn edit_holding(
    routes: &NativeRoutes,
    owner: u64,
    command: &str,
    id: i64,
    position: Position,
    expected: Option<u64>,
) -> Result<Option<String>, ReadError> {
    let proof = HoldingProof::new(owner, CHANGE_RECEIPTS, command, id, &(&position, expected))?;
    if proof.accepted(routes).await? {
        return Ok(Some(proof.holding_id));
    }
    let key = trading_row_key(owner, HOLDINGS, &[json!(id)]).ok_or(ReadError::InvalidReceipt)?;

    let Some((mut row, current)) = current_holding(routes, owner, id, &key).await? else {
        return Ok(None);
    };
    // After the preflight, the store compares the version in the same command
    // that publishes the update and its receipt.
    let version = expected.unwrap_or(current);
    row.extend(
        serde_json::to_value(position)
            .map_err(|_| ReadError::InvalidReceipt)?
            .as_object()
            .ok_or(ReadError::InvalidReceipt)?
            .clone(),
    );
    row.insert("updated_at".into(), json!(now_millis()));
    proof
        .commit(
            routes,
            vec![put_mutation(
                owner,
                HOLDINGS,
                &key,
                Value::Object(row),
                version,
            )],
        )
        .await
        .map(Some)
}

async fn current_holding(
    routes: &NativeRoutes,
    owner: u64,
    id: i64,
    key: &str,
) -> Result<Option<(Map<String, Value>, u64)>, ReadError> {
    let holding = match routes
        .query(
            TRADING_GET,
            Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]),
        )
        .await
    {
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            return Ok(None)
        }
        result => result?,
    };
    if holding.is_null() {
        return Ok(None);
    }
    let row = retained_row(&holding, owner, HOLDINGS, key)
        .filter(|row| row["id"].as_i64() == Some(id) && row["user_id"].as_u64() == Some(owner))
        .and_then(Value::as_object)
        .cloned()
        .ok_or(ReadError::InvalidReceipt)?;
    let current = holding["version"]
        .as_u64()
        .ok_or(ReadError::InvalidReceipt)?;
    Ok(Some((row, current)))
}

async fn remove_holding(
    routes: &NativeRoutes,
    owner: u64,
    command: &str,
    id: i64,
    expected: Option<u64>,
) -> Result<Option<String>, ReadError> {
    let proof = HoldingProof::new(owner, CHANGE_RECEIPTS, command, id, &expected)?;
    if proof.accepted(routes).await? {
        return Ok(Some(proof.holding_id));
    }
    let key = trading_row_key(owner, HOLDINGS, &[json!(id)]).ok_or(ReadError::InvalidReceipt)?;
    let Some((row, current)) = current_holding(routes, owner, id, &key).await? else {
        return Ok(None);
    };
    let shares = row["shares"].as_f64().ok_or(ReadError::InvalidReceipt)?;
    let price = row["buy_price"].as_f64().ok_or(ReadError::InvalidReceipt)?;
    let amount = journal_amount(shares, price).ok_or(ReadError::InvalidReceipt)?;
    let transaction = scoped_id(command, TRANSACTIONS);
    let transaction_key = trading_row_key(owner, TRANSACTIONS, &[json!(transaction)])
        .ok_or(ReadError::InvalidReceipt)?;
    let now = now_millis();
    let date = tokio::task::spawn_blocking(move || {
        let seconds = now.div_euclid(1000);
        let local = format_utc_iso8601(seconds + local_utc_offset_seconds(seconds));
        local.split('T').next().unwrap_or_default().to_owned()
    })
    .await
    .map_err(|_| ReadError::InvalidReceipt)?;
    let sale = json!({
        "id":transaction,"user_id":owner,"symbol":row["symbol"],"asset_name":row["asset_name"],
        "type":"sell","shares":shares,"price":price,"amount":amount,
        "note":"清仓卖出","tx_date":date,"created_at":now,
    });
    let delete =
        json!({"action":"delete","key":key,"expected_version":expected.unwrap_or(current)});
    proof
        .commit(
            routes,
            vec![
                delete,
                put_mutation(owner, TRANSACTIONS, &transaction_key, sale, 0),
            ],
        )
        .await
        .map(Some)
}
