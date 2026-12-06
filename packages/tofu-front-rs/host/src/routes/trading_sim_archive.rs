//! Read-only simulation archive. The selected storage authority retains the
//! migrated rows. This route verifies owner, identity and historical ordering.

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, text, visit_owned_projection,
    ReadError, PLUGIN_INCOMPATIBLE,
};
use super::{
    percent_decode_segment, v4_bad_request, v4_json_response, v4_problem_with_code,
    v4_storage_problem, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use tofu_contracts::generated_api_v1::{
    TradingSimIdentity, TradingSimJournal, TradingSimJournalEntry, TradingSimSessions,
    TradingSimStats, TradingSimSummary,
};
use tofu_contracts::trading_sim_read::{Archive, INDEX_ONLY};
use tofu_storage_client::contract::{trading_list_limit, trading_row_key, TRADING_GET};

const SESSIONS: &str = "/api/v4/trading/sim/sessions";
const SESSION: &str = "/api/v4/trading/sim/session/";
const JOURNAL: &str = "/api/v4/trading/sim/journal/";
// Defaults match the retained simulator's list and journal requests.
const DEFAULT_SESSIONS: usize = 20;
const DEFAULT_JOURNAL: usize = 100;

enum View<'a> {
    Sessions,
    Session(&'a str),
    Journal(&'a str),
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let view = match path {
        SESSIONS => View::Sessions,
        path if path.starts_with(SESSION) => View::Session(&path[SESSION.len()..]),
        path if path.starts_with(JOURNAL) => View::Journal(&path[JOURNAL.len()..]),
        _ => return None,
    };
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let invalid = || v4_bad_request(method, "Invalid simulation query", path, request_id);
    let result = match view {
        View::Sessions => {
            let Some((limit, _)) = read_query(query, DEFAULT_SESSIONS, false) else {
                return Some(invalid());
            };
            sessions(routes, owner, limit)
                .await
                .map(|sessions| Some(json!(sessions)))
        }
        View::Session(raw_id) => {
            let Some(session_id) = decode_id(raw_id) else {
                return Some(invalid());
            };
            if query.is_some_and(|query| !query.is_empty()) {
                return Some(invalid());
            }
            session(routes, owner, &session_id)
                .await
                .map(|stats| stats.map(|stats| json!(stats)))
        }
        View::Journal(raw_id) => {
            let Some(session_id) = decode_id(raw_id) else {
                return Some(invalid());
            };
            let Some((limit, entry_type)) = read_query(query, DEFAULT_JOURNAL, true) else {
                return Some(invalid());
            };
            journal(routes, owner, &session_id, limit, entry_type.as_deref())
                .await
                .map(|journal| Some(json!(journal)))
        }
    };
    Some(match result {
        Ok(Some(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Ok(None) => v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "trading_sim_session_not_found",
            "Trading simulation session was not found",
            path,
            request_id,
        ),
        Err(ReadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ReadError::InvalidReceipt) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_sim_archive_integrity",
            "Retained trading simulation data is invalid",
            path,
            request_id,
        ),
    })
}

fn decode_id(raw: &str) -> Option<String> {
    let value = percent_decode_segment(raw)?;
    (!value.is_empty() && !value.contains('/') && !value.chars().any(char::is_control))
        .then_some(value)
}

fn read_query(
    query: Option<&str>,
    default_limit: usize,
    allow_type: bool,
) -> Option<(usize, Option<String>)> {
    let mut limit = None;
    let mut entry_type = None;
    for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "limit" if limit.is_none() => {
                limit = Some(
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n <= trading_list_limit())?,
                );
            }
            "type" if allow_type && entry_type.is_none() => {
                entry_type = Some(value.into_owned());
            }
            _ => return None,
        }
    }
    Some((
        limit.unwrap_or(default_limit),
        entry_type.filter(|value| !value.is_empty()),
    ))
}

#[derive(PartialEq, Eq)]
struct Header {
    id: u64,
    order_date: String,
    session_id: String,
    entry_type: String,
}

impl Header {
    fn project(row: &Value, archive: Archive) -> Result<Self, ReadError> {
        let id = row["id"]
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or(ReadError::InvalidReceipt)?;
        let session_id = row["session_id"]
            .as_str()
            .filter(|value| !value.is_empty() || matches!(archive, Archive::Journal))
            .ok_or(ReadError::InvalidReceipt)?
            .to_owned();
        let (date_field, entry_type) = match archive {
            Archive::Sessions => ("created_at", String::new()),
            Archive::Journal => (
                "sim_date",
                row["entry_type"]
                    .as_str()
                    .ok_or(ReadError::InvalidReceipt)?
                    .to_owned(),
            ),
        };
        let order_date = row[date_field]
            .as_str()
            .ok_or(ReadError::InvalidReceipt)?
            .to_owned();
        Ok(Self {
            id,
            order_date,
            session_id,
            entry_type,
        })
    }
}

async fn ranked(
    routes: &NativeRoutes,
    owner: u64,
    archive: Archive,
    limit: usize,
    newest_first: bool,
    include: impl Fn(&Header) -> bool,
) -> Result<Vec<Header>, ReadError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut rows = BTreeMap::new();
    let selected = visit_owned_projection(
        routes,
        owner,
        archive.table(),
        Some(INDEX_ONLY),
        |row, _| {
            let header = Header::project(row, archive)?;
            if include(&header) {
                rows.insert((header.order_date.clone(), header.id), header);
                if rows.len() > limit {
                    if newest_first {
                        rows.pop_first();
                    } else {
                        rows.pop_last();
                    }
                }
            }
            Ok(())
        },
    )
    .await;
    match selected {
        Err(ReadError::Storage(error)) if error.code == PLUGIN_INCOMPATIBLE => {
            if !manifest_is_missing(routes, owner).await? {
                return Err(ReadError::Storage(error));
            }
        }
        result => result?,
    }
    let mut rows: Vec<_> = rows.into_values().collect();
    if newest_first {
        rows.reverse();
    }
    Ok(rows)
}

async fn full_row(
    routes: &NativeRoutes,
    owner: u64,
    archive: Archive,
    header: &Header,
) -> Result<Value, ReadError> {
    let table = archive.table();
    let key =
        trading_row_key(owner, table, &[json!(header.id)]).ok_or(ReadError::InvalidReceipt)?;
    let payload = Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]);
    let mut receipt = routes.query(TRADING_GET, payload).await?;
    let row = retained_row(&receipt, owner, table, &key).ok_or(ReadError::InvalidReceipt)?;
    if Header::project(row, archive)? != *header {
        return Err(ReadError::InvalidReceipt);
    }
    Ok(receipt["document"]["row"].take())
}

async fn sessions(
    routes: &NativeRoutes,
    owner: u64,
    limit: usize,
) -> Result<TradingSimSessions, ReadError> {
    let archive = Archive::Sessions;
    let headers = ranked(routes, owner, archive, limit, true, |_| true).await?;
    let mut sessions = Vec::with_capacity(headers.len());
    for header in headers {
        let row = full_row(routes, owner, archive, &header).await?;
        let config = object_field(row.get("config_json"));
        let result = object_field(row.get("result_json"));
        let strategy = config
            .get("strategy")
            .and_then(Value::as_str)
            .or_else(|| config.get("risk_level").and_then(Value::as_str))
            .unwrap_or("balanced")
            .to_owned();
        sessions.push(TradingSimSummary {
            session: identity(&row)?,
            created_at: header.order_date,
            strategy,
            config,
            metrics: object_field(result.get("metrics")),
            benchmark: object_field(result.get("benchmark")),
        });
    }
    Ok(TradingSimSessions { sessions })
}

async fn session(
    routes: &NativeRoutes,
    owner: u64,
    session_id: &str,
) -> Result<Option<TradingSimStats>, ReadError> {
    let archive = Archive::Sessions;
    // The original authority required a unique session ID. A second match
    // proves archive corruption even if both rows appear on different pages.
    let headers = ranked(routes, owner, archive, 2, true, |row| {
        row.session_id == session_id
    })
    .await?;
    let header = match headers.as_slice() {
        [] => return Ok(None),
        [header] => header,
        _ => return Err(ReadError::InvalidReceipt),
    };
    let row = full_row(routes, owner, archive, header).await?;
    let result = object_field(row.get("result_json"));
    let metrics = object_field(result.get("metrics"));
    let total_fees = metrics
        .get("total_fees")
        .and_then(Value::as_number)
        .or_else(|| result.get("total_fees").and_then(Value::as_number))
        .cloned()
        .unwrap_or_else(|| 0.into());
    let trade_count = row["total_trades"].as_i64().unwrap_or_default().max(0);
    Ok(Some(TradingSimStats {
        session: identity(&row)?,
        trade_count,
        total_trades: trade_count,
        winning_trades: row["winning_trades"].as_i64().unwrap_or_default().max(0),
        total_pnl: number_or_zero(&row, "total_pnl"),
        total_fees,
        metrics,
        benchmark: object_field(result.get("benchmark")),
    }))
}

async fn journal(
    routes: &NativeRoutes,
    owner: u64,
    session_id: &str,
    limit: usize,
    entry_type: Option<&str>,
) -> Result<TradingSimJournal, ReadError> {
    let archive = Archive::Journal;
    let headers = ranked(routes, owner, archive, limit, entry_type.is_none(), |row| {
        row.session_id == session_id && entry_type.is_none_or(|entry| row.entry_type == entry)
    })
    .await?;
    let mut entries = Vec::with_capacity(headers.len());
    for header in headers {
        let row = full_row(routes, owner, archive, &header).await?;
        let mut signals = object_field(row.get("signals_json"));
        if let Some(actions) = signals.get_mut("actions").and_then(Value::as_array_mut) {
            for action in actions.iter_mut().filter_map(Value::as_object_mut) {
                if !action.contains_key("symbol_name") {
                    if let Some(symbol) = action.get("symbol").and_then(Value::as_str) {
                        action.insert("symbol_name".into(), json!(symbol));
                    }
                }
            }
        }
        entries.push(TradingSimJournalEntry {
            id: header.id.to_string(),
            session_id: header.session_id,
            sim_date: header.order_date,
            entry_type: header.entry_type,
            action: text(&row, "action"),
            symbol: text(&row, "symbol"),
            amount: number_or_zero(&row, "amount"),
            reasoning: text(&row, "reasoning"),
            signals,
            confidence: row["confidence"].as_i64().unwrap_or_default(),
            created_at: text(&row, "created_at"),
        });
    }
    Ok(TradingSimJournal { journal: entries })
}

fn identity(row: &Value) -> Result<TradingSimIdentity, ReadError> {
    Ok(TradingSimIdentity {
        session_id: text(row, "session_id"),
        status: text(row, "status"),
        start_date: text(row, "start_date"),
        end_date: text(row, "end_date"),
        initial_capital: row["initial_capital"]
            .as_number()
            .cloned()
            .ok_or(ReadError::InvalidReceipt)?,
    })
}

fn number_or_zero(row: &Value, name: &str) -> serde_json::Number {
    row[name].as_number().cloned().unwrap_or_else(|| 0.into())
}

fn object_field(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::String(value)) => serde_json::from_str(value).unwrap_or_default(),
        _ => Map::new(),
    }
}
