//! Performance report over the verified terminal prefix of one owned replay.

use super::{visit_replay_steps, NativeRoutes, ReadError};
use serde::Deserialize;
use serde_json::{Number, Value};
use tofu_api_contracts::generated_api_v1::{
    GetTradingReplayPerformanceResponseN200Data as Performance,
    GetTradingReplayPerformanceResponseN200DataDrawdown as Drawdown,
    GetTradingReplayPerformanceResponseN200DataEquityCurveItem as CurvePoint,
    GetTradingReplayPerformanceResponseN200DataRisk as RiskView,
    GetTradingReplayPerformanceResponseN200DataStatus as TerminalStatus,
};
use tofu_contracts::{
    trading_equity::{backtest_risk, maximum_drawdown},
    trading_replay_read::EquityObservation,
};
use tofu_storage_client::{
    contract::canonical_trading_run_id, trading_archive::valid_trading_date,
};

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: u64,
    run_id: &str,
    header: &Value,
    version: u64,
) -> Result<Value, ReadError> {
    let status = match header["state"]["status"].as_str() {
        Some("complete") => TerminalStatus::Complete,
        Some("cancelled") => TerminalStatus::Cancelled,
        _ => return Err(ReadError::InvalidReceipt),
    };
    let observed = settled_observations(routes, owner, run_id, header, version).await?;
    let report = summarize(run_id, status, &observed).ok_or(ReadError::InvalidReceipt)?;
    serde_json::to_value(report).map_err(|_| ReadError::InvalidReceipt)
}

pub(super) async fn settled_observations(
    routes: &NativeRoutes,
    owner: u64,
    run_id: &str,
    header: &Value,
    version: u64,
) -> Result<Vec<EquityObservation>, ReadError> {
    let status = header["state"]["status"]
        .as_str()
        .ok_or(ReadError::InvalidReceipt)?;
    // The header has one version for creation, one per accepted day, and
    // one extra for cancellation when it freezes the settled frontier.
    let lifecycle_writes = match status {
        "complete" => 1,
        "cancelled" => 2,
        _ => return Err(ReadError::InvalidReceipt),
    };
    let expected_days = version
        .checked_sub(lifecycle_writes)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or(ReadError::InvalidReceipt)?;
    let frontier = match header.get("settled_through") {
        Some(Value::Null) if status == "cancelled" && expected_days == 0 => None,
        Some(Value::String(date)) if expected_days > 0 && valid_trading_date(date) => {
            Some(date.as_str())
        }
        _ => return Err(ReadError::InvalidReceipt),
    };
    let mut observed = Vec::new();
    visit_replay_steps(routes, owner, run_id, |row, row_version| {
        let frontier = frontier.ok_or(ReadError::InvalidReceipt)?;
        let date = row["date"]
            .as_str()
            .filter(|date| valid_trading_date(date))
            .ok_or(ReadError::InvalidReceipt)?;
        let request_id = row["request_id"]
            .as_str()
            .ok_or(ReadError::InvalidReceipt)?;
        let day_status = if status == "complete" && date == frontier {
            "complete"
        } else {
            "running"
        };
        if observed.len() == expected_days
            || row_version != 1
            || row["run_id"] != run_id
            || canonical_trading_run_id(request_id).as_deref() != Some(request_id)
            || date > frontier
            || row["status"] != day_status
        {
            return Err(ReadError::InvalidReceipt);
        }
        let day: EquityObservation = EquityObservation::deserialize(&row["report"])
            .map_err(|_| ReadError::InvalidReceipt)?;
        if day.date != date
            || ![day.equity, day.cash, day.total_fees]
                .iter()
                .all(|value| value.is_finite())
            || day.winning_trades > day.closed_trades
        {
            return Err(ReadError::InvalidReceipt);
        }
        observed.push(day);
        Ok(())
    })
    .await?;
    observed.sort_unstable_by(|left, right| left.date.cmp(&right.date));
    if observed.len() != expected_days
        || observed.last().map(|day| day.date.as_str()) != frontier
        || observed.windows(2).any(|days| {
            days[0].date >= days[1].date
                || days[0].total_fees > days[1].total_fees
                || days[0].closed_trades > days[1].closed_trades
                || days[0].winning_trades > days[1].winning_trades
        })
    {
        return Err(ReadError::InvalidReceipt);
    }
    Ok(observed)
}

fn summarize(
    run_id: &str,
    status: TerminalStatus,
    observed: &[EquityObservation],
) -> Option<Performance> {
    let first = observed.first();
    let last = observed.last();
    let total_return_pct = match (first, last) {
        (Some(first), Some(last)) if first.equity > 0.0 => Some(Number::from_f64(
            (last.equity - first.equity) / first.equity * 100.0,
        )?),
        _ => None,
    };
    let (drawdown, risk) = if let Some(last) = last {
        let dates: Vec<_> = observed.iter().map(|day| day.date.as_str()).collect();
        let equity: Vec<_> = observed.iter().map(|day| day.equity).collect();
        let result = maximum_drawdown(&equity, &dates).ok()?;
        let drawdown = Drawdown {
            percent: Number::from_f64(result.fraction * 100.0)?,
            peak_date: result.peak_date.into(),
            trough_date: result.trough_date.into(),
            periods_to_trough: i64::try_from(result.periods_to_trough).ok()?,
        };
        let risk = backtest_risk(&equity, result.fraction)
            .ok()
            .and_then(|risk| {
                Some(RiskView {
                    annualized_return_pct: risk.annualized_return_pct.and_then(Number::from_f64),
                    annualized_volatility_pct: Number::from_f64(risk.annualized_volatility_pct)?,
                    sharpe_ratio: Number::from_f64(risk.sharpe_ratio)?,
                    sortino_ratio: Number::from_f64(risk.sortino_ratio)?,
                    calmar_ratio: risk.calmar_ratio.and_then(Number::from_f64),
                    profit_factor: risk.profit_factor.and_then(Number::from_f64),
                    win_rate_pct: Number::from_f64(
                        last.winning_trades as f64 / last.closed_trades.max(1) as f64 * 100.0,
                    )?,
                })
            });
        (Some(drawdown), risk)
    } else {
        (None, None)
    };
    Some(Performance {
        run_id: run_id.into(),
        status,
        first_equity: first.and_then(|day| Number::from_f64(day.equity)),
        final_equity: last.and_then(|day| Number::from_f64(day.equity)),
        total_return_pct,
        drawdown,
        risk,
        total_fees: Number::from_f64(last.map_or(0.0, |day| day.total_fees))?,
        closed_trades: i64::try_from(last.map_or(0, |day| day.closed_trades)).ok()?,
        winning_trades: i64::try_from(last.map_or(0, |day| day.winning_trades)).ok()?,
        equity_curve: observed
            .iter()
            .map(|day| {
                Some(CurvePoint {
                    date: day.date.clone(),
                    equity: Number::from_f64(day.equity)?,
                    cash: Number::from_f64(day.cash)?,
                })
            })
            .collect::<Option<_>>()?,
    })
}
