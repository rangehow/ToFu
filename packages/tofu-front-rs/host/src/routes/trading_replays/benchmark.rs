//! Compare a terminal replay with one index using dates observed by both.

use super::super::trading_market_coverage::visit_shared_archive;
use super::{performance, NativeRoutes, ReadError};
use serde_json::{json, Number, Value};
use std::collections::BTreeMap;
use tofu_api_contracts::generated_api_v1::{
    TradingReplayBenchmark, TradingReplayBenchmarkDay, TradingReplayBenchmarkSource,
};
use tofu_contracts::{trading_market_coverage, trading_replay_read::EquityObservation};

pub(super) const DEFAULT_INDEX: &str = "1.000300";

pub(super) fn index_name(code: &str) -> Option<&'static str> {
    trading_market_coverage::dataset("indices")?
        .groups
        .get(code)
        .map(String::as_str)
}

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: u64,
    run_id: &str,
    header: &Value,
    version: u64,
    code: &str,
) -> Result<TradingReplayBenchmark, ReadError> {
    let dataset = trading_market_coverage::dataset("indices").ok_or(ReadError::InvalidReceipt)?;
    let name = index_name(code).ok_or(ReadError::InvalidReceipt)?;
    let observed =
        performance::settled_observations(routes, owner, run_id, header, version).await?;
    let mut candidates = BTreeMap::<String, (i64, Value)>::new();
    if let (Some(first), Some(last)) = (observed.first(), observed.last()) {
        visit_shared_archive(
            routes,
            owner,
            dataset,
            &first.date,
            &last.date,
            json!(trading_market_coverage::index_close_view()),
            |date, group, row| {
                if group != Some(code)
                    || observed
                        .binary_search_by(|day| day.date.as_str().cmp(date))
                        .is_err()
                    || row["close"].is_null()
                {
                    return Ok(());
                }
                let id = row["id"].as_i64().ok_or(ReadError::InvalidReceipt)?;
                if candidates
                    .get(date)
                    .is_none_or(|(current, _)| id > *current)
                {
                    candidates.insert(date.to_owned(), (id, row["close"].clone()));
                }
                Ok(())
            },
        )
        .await?;
    }
    let indexed = candidates
        .into_iter()
        .map(|(date, (_, value))| {
            let close = value
                .as_f64()
                .filter(|close| close.is_finite() && *close > 0.0)
                .ok_or(ReadError::InvalidReceipt)?;
            Ok((date, close))
        })
        .collect::<Result<_, ReadError>>()?;
    project(run_id, code, name, &observed, &indexed).ok_or(ReadError::InvalidReceipt)
}

fn project(
    run_id: &str,
    code: &str,
    name: &str,
    observed: &[EquityObservation],
    indexed: &BTreeMap<String, f64>,
) -> Option<TradingReplayBenchmark> {
    let common: Vec<_> = observed
        .iter()
        .filter_map(|day| indexed.get(&day.date).map(|close| (day, *close)))
        .collect();
    let first = common.first().copied();
    let mut curve = Vec::with_capacity(common.len());
    if let Some((base, reference)) = first {
        for (day, close) in &common {
            let normal = (base.equity > 0.0).then(|| (close / reference) * base.equity);
            if normal.is_some_and(|value| !value.is_finite()) {
                return None;
            }
            curve.push(TradingReplayBenchmarkDay {
                date: day.date.clone(),
                equity: Number::from_f64(day.equity)?,
                index_close: Number::from_f64(*close)?,
                index_equity: normal.and_then(Number::from_f64),
            });
        }
    }
    let mut benchmark_return_pct = None;
    let mut replay_return_pct = None;
    if let (Some((first, reference)), Some((last, close))) = (first, common.last().copied()) {
        if first.date != last.date {
            benchmark_return_pct = Some((close - reference) / reference * 100.0);
            if first.equity > 0.0 {
                replay_return_pct = Some((last.equity - first.equity) / first.equity * 100.0);
            }
        }
    }
    let alpha_pct = replay_return_pct
        .zip(benchmark_return_pct)
        .map(|(replay, benchmark)| replay - benchmark);
    if [benchmark_return_pct, replay_return_pct, alpha_pct]
        .into_iter()
        .flatten()
        .any(|value| !value.is_finite())
    {
        return None;
    }
    Some(TradingReplayBenchmark {
        run_id: run_id.into(),
        index_id: code.into(),
        index_name: name.into(),
        source: TradingReplayBenchmarkSource::RetainedArchive,
        benchmark_return_pct: benchmark_return_pct.and_then(Number::from_f64),
        replay_return_pct: replay_return_pct.and_then(Number::from_f64),
        alpha_pct: alpha_pct.and_then(Number::from_f64),
        curve,
    })
}
