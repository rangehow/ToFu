//! Owner-scoped Strategy Lab reads over migrated strategy and observation rows.

use super::trading::{require_trading_owner, text, visit_sim_archive, ReadError};
use super::{
    v4_bad_request, v4_json_response, v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{Number, Value};
use std::collections::BTreeMap;
use tofu_api_contracts::generated_api_v1::{
    TradingStrategyAggregate, TradingStrategyArchive, TradingStrategyObservation,
    TradingStrategyPerformance, TradingStrategyRecord,
};
use tofu_contracts::trading_sim_read::Archive;

const PATH: &str = "/api/v4/trading/sim/strategies";
// Retained per-strategy journal window.
const RECENT_OBSERVATIONS: usize = 5;

#[inline(never)]
pub(super) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != PATH || !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    if query.is_some_and(|query| !query.is_empty()) {
        return Some(v4_bad_request(
            method,
            "Invalid strategy archive query",
            path,
            request_id,
        ));
    }
    Some(match analytics(routes, owner).await {
        Ok(data) => v4_json_response(method, StatusCode::OK, &serde_json::json!(data), request_id),
        Err(ReadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ReadError::InvalidReceipt) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_strategy_archive_integrity",
            "Retained trading strategy data is invalid",
            path,
            request_id,
        ),
    })
}

async fn analytics(routes: &NativeRoutes, owner: u64) -> Result<TradingStrategyArchive, ReadError> {
    let mut strategies = Vec::new();
    let mut owned = BTreeMap::new();
    visit_sim_archive(routes, owner, Archive::Strategies, |row, _| {
        let id = positive_id(row, "id")?;
        owned.insert(id, Performance::default());
        strategies.push((
            id,
            TradingStrategyRecord {
                id: id.to_string(),
                name: text(row, "name"),
                r#type: text(row, "type"),
                logic: text(row, "logic"),
                scenario: text(row, "scenario"),
                status: text(row, "status"),
                source: text(row, "source"),
                created_at: text(row, "created_at"),
            },
        ));
        Ok(())
    })
    .await?;
    strategies.sort_unstable_by(|(left_id, left), (right_id, right)| {
        (&left.r#type, &left.name, left_id).cmp(&(&right.r#type, &right.name, right_id))
    });

    if !owned.is_empty() {
        visit_sim_archive(routes, owner, Archive::Performance, |row, _| {
            let strategy = positive_id(row, "strategy_id")?;
            if let Some(performance) = owned.get_mut(&strategy) {
                performance.record(row)?;
            }
            Ok(())
        })
        .await?;
    }
    let performance: BTreeMap<_, _> = owned
        .into_iter()
        .filter(|(_, record)| !record.recent.is_empty())
        .map(|(id, record)| (id.to_string(), record.summary()))
        .collect();
    let mut strategy_win_rate = Mean::default();
    for win_rate in performance
        .values()
        .filter_map(|data| data.win_rate.as_ref())
    {
        if let Some(rate) = win_rate.as_f64() {
            strategy_win_rate.record(rate);
        }
    }
    let aggregate = TradingStrategyAggregate {
        total_strategies: strategies.len() as i64,
        active_count: strategies
            .iter()
            .filter(|(_, row)| row.status == "active")
            .count() as i64,
        with_performance_data: strategy_win_rate.count,
        avg_win_rate: strategy_win_rate.rounded(1),
    };
    Ok(TradingStrategyArchive {
        strategies: strategies.into_iter().map(|(_, row)| row).collect(),
        performance,
        aggregate,
        type_labels: BTreeMap::from([
            ("buy_signal".into(), "📈 买入信号".into()),
            ("sell_signal".into(), "📉 卖出信号".into()),
            ("risk_control".into(), "🛡️ 风险控制".into()),
            ("allocation".into(), "⚖️ 资产配置".into()),
            ("timing".into(), "⏰ 择时策略".into()),
            ("observation".into(), "👁️ 观察指标".into()),
        ]),
    })
}

fn positive_id(row: &Value, field: &str) -> Result<u64, ReadError> {
    row[field]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or(ReadError::InvalidReceipt)
}

#[derive(Default)]
struct Mean {
    count: i64,
    value: f64,
}

impl Mean {
    fn record(&mut self, value: f64) {
        self.count += 1;
        let count = self.count as f64;
        // The weighted form keeps finite retained returns from overflowing
        // the numerator even when their sum would exceed the wire number.
        self.value = self.value * ((count - 1.0) / count) + value / count;
    }

    fn rounded(&self, digits: usize) -> Option<Number> {
        (self.count > 0)
            .then(|| rounded(self.value, digits))
            .flatten()
    }
}

#[derive(Default)]
struct Performance {
    returns: Mean,
    wins: i64,
    range: Option<(f64, f64)>,
    recent: BTreeMap<(String, u64), TradingStrategyObservation>,
}

impl Performance {
    fn record(&mut self, row: &Value) -> Result<(), ReadError> {
        let id = positive_id(row, "id")?;
        let sample = match &row["return_pct"] {
            Value::Null => None,
            Value::Number(number) => Some(number.clone()),
            _ => return Err(ReadError::InvalidReceipt),
        };
        if let Some(value) = sample.as_ref().and_then(Number::as_f64) {
            self.returns.record(value);
            self.wins += i64::from(value > 0.0);
            self.range = Some(self.range.map_or((value, value), |(worst, best)| {
                (worst.min(value), best.max(value))
            }));
        }
        let date = text(row, "created_at");
        self.recent.insert(
            (date.clone(), id),
            TradingStrategyObservation {
                return_pct: sample,
                source: text(row, "source"),
                date,
            },
        );
        if self.recent.len() > RECENT_OBSERVATIONS {
            self.recent.pop_first();
        }
        Ok(())
    }

    fn summary(self) -> TradingStrategyPerformance {
        let total_uses = self.returns.count;
        TradingStrategyPerformance {
            win_rate: (total_uses > 0)
                .then(|| rounded(self.wins as f64 / total_uses as f64 * 100.0, 1))
                .flatten(),
            avg_return: self.returns.rounded(2),
            best_return: self.range.and_then(|(_, best)| rounded(best, 2)),
            worst_return: self.range.and_then(|(worst, _)| rounded(worst, 2)),
            total_uses,
            recent: self.recent.into_values().rev().collect(),
        }
    }
}

fn rounded(value: f64, digits: usize) -> Option<Number> {
    format!("{value:.digits$}").parse().ok()
}
