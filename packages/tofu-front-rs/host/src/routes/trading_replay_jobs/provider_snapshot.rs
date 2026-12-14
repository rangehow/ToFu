//! Acquire and validate exact listed-security bars for trading storage and replay.

use super::super::trading_asset_search::TradingAssetSearchPort;
use super::super::trading_provider_history::{ProviderHistoryError, TradingProviderHistoryPort};
use super::{JobError, NativeRoutes};
use crate::routes::trading_price_snapshots::{self, PRICE_SNAPSHOT_ID};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tofu_api_contracts::generated_api_v1::{
    GetTradingProviderMarketHistoryParams as HistoryQuery, TradingAssetMarket, TradingAssetSearch,
    TradingAssetSearchUnavailableSourcesItem, TradingProviderMarketHistoryPriceBasis,
    TradingReplayProviderAsset as Asset, TradingReplayProviderAssetMarket,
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

pub(in crate::routes) fn qualified_symbol(asset: &Asset) -> Option<String> {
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
    let assets = Vec::<Asset>::deserialize(scenario.get(SYMBOLS)?).ok()?;
    valid_selection(&assets, start, end).then_some(Plan { assets, start, end })
}

pub(in crate::routes) fn valid_selection(assets: &[Asset], start: &str, end: &str) -> bool {
    let mut symbols = BTreeSet::new();
    valid_trading_date(start)
        && valid_trading_date(end)
        && start <= end
        && !assets.is_empty()
        && assets
            .iter()
            .all(|asset| qualified_symbol(asset).is_some_and(|symbol| symbols.insert(symbol)))
}

pub(super) fn valid(scenario: &Value) -> bool {
    plan(scenario).is_some()
}

pub(super) fn matches_request(saved: &Value, asked: &Value) -> bool {
    let source = [SYMBOLS, PRICE_SNAPSHOT_ID]
        .into_iter()
        .find_map(|field| asked["scenario"].get(field).map(|value| (field, value)));
    let Some((field, requested)) = source else {
        return saved == asked;
    };
    if saved["contract"] != asked["contract"] || saved.get(field) != Some(requested) {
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
    scenario.insert(field.into(), requested.clone());
    Value::Object(scenario) == asked["scenario"]
}

pub(super) async fn resolve(
    routes: &NativeRoutes,
    owner: u64,
    request: Value,
) -> Result<Value, JobError> {
    if request["scenario"].get(PRICE_SNAPSHOT_ID).is_some() {
        let series =
            trading_price_snapshots::for_replay(routes, owner, &request["scenario"]).await?;
        return freeze(request, PRICE_SNAPSHOT_ID, series);
    }
    if request["scenario"].get(SYMBOLS).is_none() {
        return Ok(request);
    }
    let Plan { assets, start, end } = plan(&request["scenario"]).ok_or(JobError::Integrity)?;
    let sources = ListedPrices::bound(routes)?;
    let mut fetches = JoinSet::new();
    for (position, asset) in assets.into_iter().enumerate() {
        let sources = sources.clone();
        let start = start.to_owned();
        let end = end.to_owned();
        fetches.spawn(async move {
            let captured = sources.acquire(owner, &asset, &start, &end).await?;
            Ok::<_, JobError>((position, captured))
        });
    }
    let mut series = BTreeMap::new();
    while let Some(fetched) = fetches.join_next().await {
        let (position, captured) = fetched.map_err(|_| JobError::ProviderUnavailable)??;
        series.insert(position, captured);
    }
    freeze(request, SYMBOLS, series.into_values())
}

fn freeze(
    mut request: Value,
    field: &str,
    series: impl IntoIterator<Item = PriceSeries>,
) -> Result<Value, JobError> {
    let mut listed_types = BTreeMap::new();
    let mut bars = Vec::new();
    for prices in series {
        listed_types.insert(prices.symbol, prices.kind);
        bars.extend(prices.bars);
    }
    let scenario = request["scenario"]
        .as_object_mut()
        .ok_or(JobError::Integrity)?;
    let selection = scenario.remove(field).ok_or(JobError::Integrity)?;
    scenario.insert("bars".into(), Value::Array(bars));
    scenario.insert(LISTED_TYPES.into(), json!(listed_types));
    request[field] = selection;
    Ok(request)
}

#[derive(Clone)]
pub(in crate::routes) struct ListedPrices {
    provider: Arc<dyn TradingProviderHistoryPort>,
    catalogue: Arc<dyn TradingAssetSearchPort>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::routes) struct PriceSeries {
    pub symbol: String,
    pub kind: String,
    pub bars: Vec<Value>,
}

impl PriceSeries {
    pub(in crate::routes) fn validates(&self, symbol: &str, start: &str, end: &str) -> bool {
        let mut last = "";
        self.symbol == symbol
            && matches!(self.kind.as_str(), "stock" | "etf" | "bond")
            && !self.bars.is_empty()
            && self.bars.iter().all(|bar| {
                let Some(date) = bar["date"].as_str() else {
                    return false;
                };
                let valid = bar["symbol"] == symbol
                    && bar.as_object().is_some_and(|row| row.len() == 4)
                    && valid_trading_date(date)
                    && (start..=end).contains(&date)
                    && last < date
                    && ["open", "close"].iter().all(|field| {
                        bar[field]
                            .as_f64()
                            .is_some_and(|price| price.is_finite() && price > 0.0)
                    });
                last = date;
                valid
            })
    }
}

impl ListedPrices {
    pub(in crate::routes) fn bound(routes: &NativeRoutes) -> Result<Self, JobError> {
        Ok(Self {
            provider: routes
                .trading_provider_history
                .clone()
                .ok_or(JobError::ProviderUnavailable)?,
            catalogue: routes
                .trading_asset_search
                .clone()
                .ok_or(JobError::ProviderUnavailable)?,
        })
    }

    pub(in crate::routes) async fn acquire(
        &self,
        owner: u64,
        asset: &Asset,
        start: &str,
        end: &str,
    ) -> Result<PriceSeries, JobError> {
        let symbol = qualified_symbol(asset).ok_or(JobError::Integrity)?;
        let query = HistoryQuery {
            market: listed_market(asset).0,
            code: asset.code.clone(),
            start_date: start.into(),
            end_date: end.into(),
        };
        let catalogue = self
            .catalogue
            .search(owner, &query.code)
            .await
            .map_err(|_| JobError::ProviderUnavailable)?;
        let kind = instrument_type(&query, catalogue)?.to_owned();
        let answer = self
            .provider
            .history(owner, query)
            .await
            .map_err(|error| match error {
                ProviderHistoryError::Unavailable => JobError::ProviderUnavailable,
                ProviderHistoryError::InvalidResponse => JobError::ProviderIntegrity,
            })?;
        if answer.market != listed_market(asset).0
            || answer.code != asset.code
            || answer.price_basis != TradingProviderMarketHistoryPriceBasis::UnadjustedClose
        {
            return Err(JobError::ProviderIntegrity);
        }
        if answer.history.is_empty() {
            return Err(JobError::ProviderEmpty);
        }
        let series = PriceSeries {
            bars: answer
                .history
                .into_iter()
                .map(|bar| json!({"symbol":symbol,"date":bar.date,"open":bar.open,"close":bar.nav}))
                .collect(),
            symbol,
            kind,
        };
        series
            .validates(&series.symbol, start, end)
            .then_some(series)
            .ok_or(JobError::ProviderIntegrity)
    }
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
