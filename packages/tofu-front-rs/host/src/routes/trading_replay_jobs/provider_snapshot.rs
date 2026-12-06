//! Acquire listed-security bars before admitting an immutable replay job.

use super::super::trading_provider_history::ProviderHistoryError;
use super::{JobError, NativeRoutes};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tofu_contracts::generated_api_v1::{
    GetTradingProviderMarketHistoryParams as HistoryQuery, TradingAssetMarket, TradingAssetSearch,
    TradingAssetSearchUnavailableSourcesItem, TradingProviderMarketHistory,
    TradingProviderMarketHistoryPriceBasis, TradingReplayProviderAsset as Asset,
    TradingReplayProviderAssetMarket,
};
use tofu_storage_client::trading_archive::valid_trading_date;
use tokio::task::JoinSet;

const SYMBOLS: &str = "provider_assets";
const LISTED_TYPES: &str = "listed_asset_types";

fn listed_market(asset: &Asset) -> (TradingAssetMarket, &'static str) {
    match asset.market {
        TradingReplayProviderAssetMarket::SH => (TradingAssetMarket::SH, "SH"),
        TradingReplayProviderAssetMarket::SZ => (TradingAssetMarket::SZ, "SZ"),
    }
}

fn qualified_symbol(asset: &Asset) -> Option<String> {
    let (_, market) = listed_market(asset);
    (asset.code.len() == 6 && asset.code.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| format!("{market}.{}", asset.code))
}

struct Plan<'a> {
    assets: Vec<Asset>,
    start: &'a str,
    end: &'a str,
}

fn plan(scenario: &Value) -> Option<Plan<'_>> {
    let start = scenario["config"]["start_date"].as_str()?;
    let end = scenario["config"]["end_date"].as_str()?;
    if !valid_trading_date(start) || !valid_trading_date(end) || start > end {
        return None;
    }
    let assets = Vec::<Asset>::deserialize(scenario.get(SYMBOLS)?).ok()?;
    let mut symbols = BTreeSet::new();
    if assets.is_empty()
        || !assets
            .iter()
            .all(|asset| qualified_symbol(asset).is_some_and(|symbol| symbols.insert(symbol)))
    {
        return None;
    }
    Some(Plan { assets, start, end })
}

pub(super) fn valid(scenario: &Value) -> bool {
    plan(scenario).is_some()
}

pub(super) fn matches_request(saved: &Value, asked: &Value) -> bool {
    let Some(requested) = asked["scenario"].get(SYMBOLS) else {
        return saved == asked;
    };
    if saved["contract"] != asked["contract"] || saved.get(SYMBOLS) != Some(requested) {
        return false;
    }
    let Some(mut scenario) = saved["scenario"].as_object().cloned() else {
        return false;
    };
    if !scenario.remove("bars").is_some_and(|bars| bars.is_array()) {
        return false;
    }
    if !scenario
        .remove(LISTED_TYPES)
        .is_some_and(|types| types.is_object())
    {
        return false;
    }
    scenario.insert(SYMBOLS.into(), requested.clone());
    Value::Object(scenario) == asked["scenario"]
}

pub(super) async fn resolve(
    routes: &NativeRoutes,
    owner: u64,
    mut request: Value,
) -> Result<Value, JobError> {
    if request["scenario"].get(SYMBOLS).is_none() {
        return Ok(request);
    }
    let Plan { assets, start, end } = plan(&request["scenario"]).ok_or(JobError::Integrity)?;
    let provider = routes
        .trading_provider_history
        .as_ref()
        .ok_or(JobError::ProviderUnavailable)?;
    let catalogue = routes
        .trading_asset_search
        .as_ref()
        .ok_or(JobError::ProviderUnavailable)?;
    let mut fetches = JoinSet::new();
    for (position, asset) in assets.into_iter().enumerate() {
        let provider = provider.clone();
        let catalogue = catalogue.clone();
        let query = HistoryQuery {
            market: listed_market(&asset).0,
            code: asset.code.clone(),
            start_date: start.into(),
            end_date: end.into(),
        };
        fetches.spawn(async move {
            let catalogue = catalogue
                .search(owner, &query.code)
                .await
                .map_err(|_| JobError::ProviderUnavailable)?;
            let kind = instrument_type(&query, catalogue)?;
            let answer =
                provider
                    .history(owner, query.clone())
                    .await
                    .map_err(|error| match error {
                        ProviderHistoryError::Unavailable => JobError::ProviderUnavailable,
                        ProviderHistoryError::InvalidResponse => JobError::ProviderIntegrity,
                    })?;
            let bars = snapshot(&asset, &query.start_date, &query.end_date, answer)?;
            let symbol = qualified_symbol(&asset).ok_or(JobError::Integrity)?;
            Ok::<_, JobError>((position, bars, symbol, kind))
        });
    }
    let mut series = BTreeMap::new();
    let mut listed_types = BTreeMap::new();
    while let Some(fetched) = fetches.join_next().await {
        let (position, bars, symbol, kind) =
            fetched.map_err(|_| JobError::ProviderUnavailable)??;
        series.insert(position, bars);
        listed_types.insert(symbol, kind);
    }
    let scenario = request["scenario"]
        .as_object_mut()
        .ok_or(JobError::Integrity)?;
    let assets = scenario.remove(SYMBOLS).ok_or(JobError::Integrity)?;
    scenario.insert(
        "bars".into(),
        Value::Array(series.into_values().flatten().collect()),
    );
    scenario.insert(LISTED_TYPES.into(), json!(listed_types));
    request[SYMBOLS] = assets;
    Ok(request)
}

fn instrument_type(
    query: &HistoryQuery,
    catalogue: TradingAssetSearch,
) -> Result<&'static str, JobError> {
    if catalogue
        .unavailable_sources
        .contains(&TradingAssetSearchUnavailableSourcesItem::Listed)
    {
        return Err(JobError::ProviderUnavailable);
    }
    let mut matches = catalogue
        .results
        .iter()
        .filter(|item| item.market == query.market && item.code == query.code);
    let listed = matches.next().ok_or(JobError::ProviderUnsupported)?;
    if matches.next().is_some() {
        return Err(JobError::ProviderIntegrity);
    }
    match listed.r#type.as_str() {
        "股票" => Ok("stock"),
        "ETF" => Ok("etf"),
        "债券" => Ok("bond"),
        _ => Err(JobError::ProviderUnsupported),
    }
}

fn snapshot(
    asset: &Asset,
    start: &str,
    end: &str,
    answer: TradingProviderMarketHistory,
) -> Result<Vec<Value>, JobError> {
    let symbol = qualified_symbol(asset).ok_or(JobError::Integrity)?;
    if answer.market != listed_market(asset).0
        || answer.code != asset.code
        || answer.price_basis != TradingProviderMarketHistoryPriceBasis::UnadjustedClose
    {
        return Err(JobError::ProviderIntegrity);
    }
    if answer.history.is_empty() {
        return Err(JobError::ProviderEmpty);
    }
    let mut last = String::new();
    let mut rows = Vec::with_capacity(answer.history.len());
    for bar in answer.history {
        let has_price = |value: &Option<serde_json::Number>| {
            value
                .as_ref()
                .and_then(serde_json::Number::as_f64)
                .is_some_and(|price| price.is_finite() && price > 0.0)
        };
        if !valid_trading_date(&bar.date)
            || !(start..=end).contains(&bar.date.as_str())
            || bar.date <= last
            || !has_price(&bar.open)
            || !has_price(&bar.nav)
        {
            return Err(JobError::ProviderIntegrity);
        }
        rows.push(json!({"symbol":symbol,"date":bar.date,"open":bar.open,"close":bar.nav}));
        last = bar.date;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_source_request_replays_the_snapshot_and_different_inputs_conflict() {
        let mut requested = json!({"contract":"v1","scenario":{
            "config":{"start_date":"2025-01-01","end_date":"2025-01-03"},
            "provider_assets":[{"market":"SH","code":"600000"}],
        }});
        assert!(valid(&requested["scenario"]));
        let mut snapshot = requested.clone();
        let assets = snapshot["scenario"]
            .as_object_mut()
            .unwrap()
            .remove("provider_assets")
            .unwrap();
        snapshot[SYMBOLS] = assets;
        snapshot["scenario"][LISTED_TYPES] = json!({"SH.600000":"stock"});
        snapshot["scenario"]["bars"] =
            json!([{"date":"2025-01-03","symbol":"SH.600000","open":10,"close":11}]);
        assert!(matches_request(&snapshot, &requested));
        requested["scenario"]["provider_assets"][0]["code"] = json!("600001");
        assert!(!matches_request(&snapshot, &requested));
        requested["scenario"]["provider_assets"][0]["market"] = json!("fund");
        assert!(!valid(&requested["scenario"]));
    }
}
