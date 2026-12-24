//! Target Portfolio vs Actual Holdings real-time reconciliation & adoption tracking.
//!
//! Implements the pure domain model from `plugins/tofu-trading/docs/REDESIGN.md` §2:
//! - Plans are always derived fresh from approved targets vs current actual
//!   holdings and cash — never read from a stale command backlog.
//! - Unapproved targets are visible to the owner for review but never drive
//!   buy/sell actions until explicitly approved.
//! - Every skipped symbol explains the exact gate that held it back
//!   (`deadband`, `min_ticket`, `min_ticket_after_lot`, `in_flight`,
//!   `below_one_lot`, `price_missing`).
//! - Adoption tracking captures actual executed price and shares so follow-through
//!   rate and execution slippage (bps) are measurable over time.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Asset classification derived from canonical Chinese exchange/OTC ticker codes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Stock,
    Etf,
    Bond,
    Fund,
}

/// Classify a 6-digit numeric ticker code into exchange/OTC asset kind.
pub fn classify_symbol(code: &str) -> AssetKind {
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return AssetKind::Fund;
    }
    match &code[..2] {
        "60" | "68" => AssetKind::Stock,
        "51" | "15" | "16" => AssetKind::Etf,
        "11" | "12" => AssetKind::Bond,
        "00" if code.starts_with("000")
            || code.starts_with("002")
            || (code.starts_with("001") && code.as_bytes()[3] >= b'8') =>
        {
            AssetKind::Stock
        }
        "30" if code.starts_with("300") || code.starts_with("301") => AssetKind::Stock,
        _ => AssetKind::Fund,
    }
}

/// Approved or proposed target allocation for one symbol (owner-scoped).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetAllocation {
    pub symbol: String,
    #[serde(default)]
    pub asset_name: String,
    /// Target portfolio weight in percent (`0.0..=100.0`).
    pub target_weight: f64,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub approved: bool,
    #[serde(default)]
    pub proposed_by: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<i64>,
}

/// Current actual holding + latest known price basis for one symbol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActualPosition {
    pub symbol: String,
    #[serde(default)]
    pub asset_name: String,
    pub shares: f64,
    /// Latest known price/NAV per share. Non-positive or non-finite values trigger `price_missing`.
    pub price: f64,
    #[serde(default)]
    pub in_flight_shares: f64,
    #[serde(default)]
    pub lot_size: Option<f64>,
}

/// Market-rule reconciliation parameters (A-share/ETF lot sizing and transaction-cost gates).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReconcilePolicy {
    /// Minimum weight drift in percentage points required to trigger rebalancing (REDESIGN §2.2).
    pub deadband_pct: f64,
    /// Minimum order ticket amount in CNY (brokerage fee floor; REDESIGN §2.2).
    pub min_ticket_cny: f64,
}

impl Default for ReconcilePolicy {
    fn default() -> Self {
        Self {
            deadband_pct: 2.0,
            min_ticket_cny: 100.0,
        }
    }
}

/// Concrete derived rebalance action for today's plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcileAction {
    pub symbol: String,
    pub asset_name: String,
    /// `"buy"` or `"sell"`.
    pub side: String,
    pub shares: f64,
    pub amount: f64,
    pub price: f64,
    pub current_weight_pct: f64,
    pub target_weight_pct: f64,
    pub drift_pct: f64,
    pub lot_size: f64,
    pub reason: String,
}

/// Explained reason why a symbol produced no action in today's plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkippedItem {
    pub symbol: String,
    pub asset_name: String,
    /// One of `deadband`, `min_ticket`, `min_ticket_after_lot`, `in_flight`,
    /// `below_one_lot`, `price_missing`.
    pub gate: String,
    pub current_weight_pct: f64,
    pub target_weight_pct: f64,
    pub drift_pct: f64,
    pub note: String,
}

/// Per-symbol reconciliation row comparing target portfolio weight against actual holding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionDrift {
    pub symbol: String,
    pub asset_name: String,
    pub shares: f64,
    pub price: f64,
    pub market_value: f64,
    pub current_weight_pct: f64,
    pub target_weight_pct: f64,
    pub drift_pct: f64,
    pub approved_target: bool,
    pub in_flight_shares: f64,
    /// `"aligned"` | `"overweight"` | `"underweight"` | `"untargeted"` | `"unpriced"`.
    pub status: String,
}

/// Full derived daily reconciliation plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcilePlan {
    pub plan_date: String,
    pub total_equity: f64,
    pub cash: f64,
    pub holdings_value: f64,
    pub approved_weight_sum: f64,
    pub implied_cash_weight: f64,
    pub actual_cash_weight: f64,
    pub cash_drift_pct: f64,
    pub is_estimate: bool,
    pub price_basis: String,
    pub estimate_note: String,
    pub actions: Vec<ReconcileAction>,
    pub skipped: Vec<SkippedItem>,
    pub positions: Vec<PositionDrift>,
}

/// Persisted user decision for one advised action on a given plan date.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub plan_date: String,
    pub symbol: String,
    #[serde(default)]
    pub side: String,
    /// `"pending"` | `"done"` | `"skipped"` | `"expired"`.
    pub status: String,
    #[serde(default)]
    pub advised_price: f64,
    #[serde(default)]
    pub advised_shares: f64,
    #[serde(default)]
    pub advised_amount: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_shares: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slippage_bps: Option<f64>,
    #[serde(default)]
    pub acted_at: i64,
    #[serde(default)]
    pub note: String,
}

/// Aggregated adoption & execution-quality statistics across persisted action records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdoptionSummary {
    pub total: usize,
    pub done: usize,
    pub skipped: usize,
    pub pending: usize,
    pub expired: usize,
    /// Percentage (`0.0..=100.0`) of decided recommendations executed (`done / (done + skipped + expired)`).
    pub follow_through_rate: Option<f64>,
    /// Mean adverse execution slippage in basis points across `done` fills with valid prices.
    pub avg_slippage_bps: Option<f64>,
    pub recent: Vec<ActionRecord>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Infer standard China exchange lot size: 100 shares for A-shares / exchange ETFs
/// (`SH`/`SZ`/`BJ` or 6-digit exchange stocks/ETFs classified by `fees::classify` plus
/// `56xxxx`/`58xxxx` ETFs, unless fractional existing shares indicate an OTC mutual fund),
/// 1 share for OTC mutual funds or US stocks.
pub fn infer_lot_size(symbol: &str, explicit_lot: Option<f64>, shares: f64) -> f64 {
    if let Some(lot) = explicit_lot {
        if lot.is_finite() && lot >= 1.0 {
            return lot.floor();
        }
    }
    let upper = symbol.trim().to_ascii_uppercase();
    if upper.ends_with(".SH") || upper.ends_with(".SZ") || upper.ends_with(".BJ") {
        return 100.0;
    }
    if upper.len() == 6 && upper.bytes().all(|b| b.is_ascii_digit()) {
        // Exchange ETFs (51/56/58/15/16) and A-shares (60/68/00/30) trade in 100-share lots;
        // fractional existing shares indicate an OTC mutual fund (lot = 1).
        let has_fractional_shares =
            shares.is_finite() && shares > 0.0 && (shares - shares.round()).abs() > 1e-4;
        let is_exchange_lot = matches!(classify_symbol(&upper), AssetKind::Stock | AssetKind::Etf)
            || upper.starts_with("56")
            || upper.starts_with("58");
        if !has_fractional_shares && is_exchange_lot {
            return 100.0;
        }
    }
    1.0
}

/// Validate target weight (`0.0..=100.0`, finite).
pub fn validate_target_weight(weight: f64) -> Result<f64, &'static str> {
    if !weight.is_finite() || !(0.0..=100.0).contains(&weight) {
        return Err("target_weight must be a finite percentage between 0 and 100");
    }
    Ok(round2(weight))
}

/// Compute signed adverse execution slippage in basis points:
/// positive means the fill was worse than advised (paid more on a buy or received less on a sell).
pub fn compute_slippage_bps(side: &str, advised_price: f64, actual_price: f64) -> Option<f64> {
    if !advised_price.is_finite()
        || advised_price <= 0.0
        || !actual_price.is_finite()
        || actual_price <= 0.0
    {
        return None;
    }
    let ratio = (actual_price - advised_price) / advised_price;
    let adverse = if side.eq_ignore_ascii_case("sell") {
        -ratio
    } else {
        ratio
    };
    let bps = round2(adverse * 10_000.0);
    bps.is_finite().then_some(bps)
}

/// Derive the daily reconciliation plan from approved targets and actual holdings/cash.
pub fn compute_reconcile_plan(
    plan_date: impl Into<String>,
    cash: f64,
    positions: &[ActualPosition],
    targets: &[TargetAllocation],
    completed_today: &BTreeSet<String>,
    policy: ReconcilePolicy,
    is_estimate: bool,
    price_basis: impl Into<String>,
    estimate_note: impl Into<String>,
) -> ReconcilePlan {
    let default_policy = ReconcilePolicy::default();
    let policy = ReconcilePolicy {
        deadband_pct: if policy.deadband_pct.is_finite() && policy.deadband_pct >= 0.0 {
            policy.deadband_pct
        } else {
            default_policy.deadband_pct
        },
        min_ticket_cny: if policy.min_ticket_cny.is_finite() && policy.min_ticket_cny >= 0.0 {
            policy.min_ticket_cny
        } else {
            default_policy.min_ticket_cny
        },
    };
    let cash = if cash.is_finite() && cash > 0.0 {
        cash
    } else {
        0.0
    };

    // Aggregate actual holdings by normalized symbol.
    let mut pos_map: BTreeMap<String, ActualPosition> = BTreeMap::new();
    for pos in positions {
        let sym = pos.symbol.trim().to_owned();
        if sym.is_empty() {
            continue;
        }
        let shares = if pos.shares.is_finite() && pos.shares > 0.0 {
            pos.shares
        } else {
            0.0
        };
        let price = if pos.price.is_finite() && pos.price > 0.0 {
            pos.price
        } else {
            0.0
        };
        let in_flight = if pos.in_flight_shares.is_finite() && pos.in_flight_shares > 0.0 {
            pos.in_flight_shares
        } else {
            0.0
        };
        pos_map
            .entry(sym.clone())
            .and_modify(|existing| {
                let prev_val = existing.shares * existing.price;
                let add_val = shares * price;
                let next_shares = existing.shares + shares;
                if next_shares.is_finite() {
                    existing.shares = next_shares;
                }
                let next_in_flight = existing.in_flight_shares + in_flight;
                if next_in_flight.is_finite() {
                    existing.in_flight_shares = next_in_flight;
                }
                if existing.asset_name.is_empty() && !pos.asset_name.is_empty() {
                    existing.asset_name = pos.asset_name.clone();
                }
                if existing.shares > 0.0 && (prev_val > 0.0 || add_val > 0.0) {
                    let next_price = if price > 0.0 && existing.price <= 0.0 {
                        price
                    } else if price > 0.0 {
                        // Prefer weighted price when holdings come from multiple lots.
                        (prev_val + add_val) / existing.shares
                    } else {
                        existing.price
                    };
                    if next_price.is_finite() && next_price > 0.0 {
                        existing.price = next_price;
                    }
                }
            })
            .or_insert(ActualPosition {
                symbol: sym,
                asset_name: pos.asset_name.clone(),
                shares,
                price,
                in_flight_shares: in_flight,
                lot_size: pos.lot_size,
            });
    }

    let mut target_map: BTreeMap<String, &TargetAllocation> = BTreeMap::new();
    for t in targets {
        let sym = t.symbol.trim();
        if sym.is_empty() || validate_target_weight(t.target_weight).is_err() {
            continue;
        }
        target_map.insert(sym.to_owned(), t);
    }
    let approved_weight_sum = round2(
        target_map
            .values()
            .filter(|t| t.approved)
            .map(|t| t.target_weight)
            .sum::<f64>(),
    );
    let implied_cash_weight = round2((100.0 - approved_weight_sum).max(0.0));

    let raw_holdings_value: f64 = pos_map
        .values()
        .map(|p| {
            let val = if p.price > 0.0 {
                p.shares * p.price
            } else {
                0.0
            };
            if val.is_finite() && val > 0.0 {
                val
            } else {
                0.0
            }
        })
        .sum();
    let holdings_value = if raw_holdings_value.is_finite() && raw_holdings_value >= 0.0 {
        raw_holdings_value
    } else {
        0.0
    };
    let raw_total_equity = cash + holdings_value;
    let total_equity = if raw_total_equity.is_finite() && raw_total_equity >= 0.0 {
        raw_total_equity
    } else {
        0.0
    };
    let actual_cash_weight = if total_equity > 0.0 {
        round2((cash / total_equity) * 100.0)
    } else {
        100.0
    };
    let cash_drift_pct = round2(implied_cash_weight - actual_cash_weight);

    let mut all_symbols: BTreeSet<String> = BTreeSet::new();
    for s in pos_map.keys() {
        all_symbols.insert(s.clone());
    }
    for (s, t) in &target_map {
        if t.approved {
            all_symbols.insert(s.clone());
        }
    }

    let mut actions = Vec::new();
    let mut skipped = Vec::new();
    let mut drift_rows = Vec::new();

    for sym in all_symbols {
        let pos = pos_map.get(&sym);
        let approved_target = target_map.get(&sym).copied().filter(|t| t.approved);
        let asset_name = pos
            .map(|p| p.asset_name.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                approved_target
                    .map(|t| t.asset_name.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&sym)
            .to_owned();
        let shares = pos.map_or(0.0, |p| p.shares);
        let price = pos.map_or(0.0, |p| p.price);
        let in_flight = pos.map_or(0.0, |p| p.in_flight_shares);
        let raw_market_value = if price > 0.0 { shares * price } else { 0.0 };
        let market_value = if raw_market_value.is_finite() && raw_market_value >= 0.0 {
            raw_market_value
        } else {
            0.0
        };
        let current_weight_pct = if total_equity > 0.0 {
            let pct = round2((market_value / total_equity) * 100.0);
            if pct.is_finite() {
                pct
            } else {
                0.0
            }
        } else {
            0.0
        };
        let target_weight_pct = approved_target.map_or(0.0, |t| round2(t.target_weight));
        let drift_pct = round2(target_weight_pct - current_weight_pct);

        let status = if price <= 0.0 && (shares > 0.0 || target_weight_pct > 0.0) {
            "unpriced"
        } else if approved_target.is_none() && shares > 0.0 {
            "untargeted"
        } else if drift_pct.abs() <= policy.deadband_pct {
            "aligned"
        } else if drift_pct > 0.0 {
            "underweight"
        } else {
            "overweight"
        };

        drift_rows.push(PositionDrift {
            symbol: sym.clone(),
            asset_name: asset_name.clone(),
            shares: round4(shares),
            price: round4(price),
            market_value: round2(market_value),
            current_weight_pct,
            target_weight_pct,
            drift_pct,
            approved_target: approved_target.is_some(),
            in_flight_shares: round4(in_flight),
            status: status.to_owned(),
        });

        // Skip action generation if the owner already recorded a decision for today.
        if completed_today.contains(&sym) {
            continue;
        }

        // Only evaluate rebalance gates when at least one approved target exists.
        if approved_weight_sum <= 0.0 {
            continue;
        }

        if price <= 0.0 {
            skipped.push(SkippedItem {
                symbol: sym,
                asset_name,
                gate: "price_missing".into(),
                current_weight_pct,
                target_weight_pct,
                drift_pct,
                note: "缺少有效价格/净值，暂无法计算建议份数，请先更新行情或补充持仓成本价。"
                    .into(),
            });
            continue;
        }

        if in_flight > 0.0 {
            skipped.push(SkippedItem {
                symbol: sym,
                asset_name,
                gate: "in_flight".into(),
                current_weight_pct,
                target_weight_pct,
                drift_pct,
                note: format!(
                    "存在 {in_flight:.0} 份在途申赎/委托，待确认后再对账，避免重复下单。"
                ),
            });
            continue;
        }

        if drift_pct.abs() <= policy.deadband_pct {
            skipped.push(SkippedItem {
                symbol: sym,
                asset_name,
                gate: "deadband".into(),
                current_weight_pct,
                target_weight_pct,
                drift_pct,
                note: format!(
                    "当前占比 {current_weight_pct:.1}% vs 目标 {target_weight_pct:.1}%（偏离 {drift_pct:+.1}%），处于 ±{:.1}% 免交易带内。",
                    policy.deadband_pct
                ),
            });
            continue;
        }

        let target_value = total_equity * (target_weight_pct / 100.0);
        let delta_value = target_value - market_value;
        if !target_value.is_finite() || !delta_value.is_finite() {
            continue;
        }
        if delta_value.abs() < policy.min_ticket_cny {
            skipped.push(SkippedItem {
                symbol: sym,
                asset_name,
                gate: "min_ticket".into(),
                current_weight_pct,
                target_weight_pct,
                drift_pct,
                note: format!(
                    "理论调仓金额 ¥{:.2} 低于最小票 ¥{:.0}，不值得产生手续费。",
                    delta_value.abs(),
                    policy.min_ticket_cny
                ),
            });
            continue;
        }

        let lot = infer_lot_size(&sym, pos.and_then(|p| p.lot_size), shares);
        let side = if delta_value > 0.0 { "buy" } else { "sell" };
        let raw_shares = delta_value.abs() / price;
        if !raw_shares.is_finite() {
            continue;
        }
        let mut rounded_shares = (raw_shares / lot).floor() * lot;
        if side == "sell" {
            // Allow full liquidation when target weight is 0% even if odd lot remains.
            if target_weight_pct <= 0.0 {
                rounded_shares = shares;
            } else {
                rounded_shares = rounded_shares.min(shares);
            }
        }
        if !rounded_shares.is_finite() {
            continue;
        }

        if rounded_shares <= 0.0 {
            skipped.push(SkippedItem {
                symbol: sym,
                asset_name,
                gate: "below_one_lot".into(),
                current_weight_pct,
                target_weight_pct,
                drift_pct,
                note: format!("按最小交易单位 {lot:.0} 份取整后不足一手（估算价 ¥{price:.4}）。"),
            });
            continue;
        }

        let rounded_amount = round2(rounded_shares * price);
        if !rounded_amount.is_finite() {
            continue;
        }
        if rounded_amount < policy.min_ticket_cny && !(side == "sell" && target_weight_pct <= 0.0) {
            skipped.push(SkippedItem {
                symbol: sym,
                asset_name,
                gate: "min_ticket_after_lot".into(),
                current_weight_pct,
                target_weight_pct,
                drift_pct,
                note: format!(
                    "按 {lot:.0} 份取整后金额 ¥{rounded_amount:.2} 低于最小票 ¥{:.0}。",
                    policy.min_ticket_cny
                ),
            });
            continue;
        }

        let reason = if side == "buy" {
            format!(
                "当前占比 {current_weight_pct:.1}%，低于目标 {target_weight_pct:.1}%（偏离 {drift_pct:+.1}%），建议补足。"
            )
        } else if target_weight_pct <= 0.0 {
            format!("当前占比 {current_weight_pct:.1}%，目标组合已清仓（0%），建议卖出。")
        } else {
            format!(
                "当前占比 {current_weight_pct:.1}%，高于目标 {target_weight_pct:.1}%（偏离 {drift_pct:+.1}%），建议减仓。"
            )
        };

        actions.push(ReconcileAction {
            symbol: sym,
            asset_name,
            side: side.to_owned(),
            shares: round4(rounded_shares),
            amount: rounded_amount,
            price: round4(price),
            current_weight_pct,
            target_weight_pct,
            drift_pct,
            lot_size: lot,
            reason,
        });
    }

    // Sells execute first to free cash, then buys; largest absolute drift first within each side.
    actions.sort_by(|a, b| {
        let side_ord = (a.side != "sell").cmp(&(b.side != "sell"));
        side_ord
            .then_with(|| b.drift_pct.abs().total_cmp(&a.drift_pct.abs()))
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    drift_rows.sort_by(|a, b| {
        b.target_weight_pct
            .total_cmp(&a.target_weight_pct)
            .then_with(|| b.market_value.total_cmp(&a.market_value))
            .then_with(|| a.symbol.cmp(&b.symbol))
    });

    ReconcilePlan {
        plan_date: plan_date.into(),
        total_equity: round2(total_equity),
        cash: round2(cash),
        holdings_value: round2(holdings_value),
        approved_weight_sum,
        implied_cash_weight,
        actual_cash_weight,
        cash_drift_pct,
        is_estimate,
        price_basis: price_basis.into(),
        estimate_note: estimate_note.into(),
        actions,
        skipped,
        positions: drift_rows,
    }
}

/// Aggregate persisted adoption records into follow-through rate and mean slippage (bps).
pub fn compute_adoption_summary(records: &[ActionRecord]) -> AdoptionSummary {
    let mut done = 0usize;
    let mut skipped = 0usize;
    let mut pending = 0usize;
    let mut expired = 0usize;
    let mut slippage_sum = 0.0_f64;
    let mut slippage_count = 0usize;

    for rec in records {
        match rec.status.as_str() {
            "done" => {
                done += 1;
                if let Some(bps) = rec.slippage_bps.filter(|v| v.is_finite()) {
                    slippage_sum += bps;
                    slippage_count += 1;
                }
            }
            "skipped" => skipped += 1,
            "expired" => expired += 1,
            _ => pending += 1,
        }
    }

    let decided = done + skipped + expired;
    let follow_through_rate = if decided > 0 {
        Some(round2((done as f64 / decided as f64) * 100.0))
    } else {
        None
    };
    let avg_slippage_bps = if slippage_count > 0 {
        Some(round2(slippage_sum / slippage_count as f64))
    } else {
        None
    };

    let mut recent = records.to_vec();
    recent.sort_by(|a, b| {
        b.acted_at
            .cmp(&a.acted_at)
            .then_with(|| b.plan_date.cmp(&a.plan_date))
            .then_with(|| a.symbol.cmp(&b.symbol))
    });

    AdoptionSummary {
        total: records.len(),
        done,
        skipped,
        pending,
        expired,
        follow_through_rate,
        avg_slippage_bps,
        recent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(symbol: &str, weight: f64, approved: bool) -> TargetAllocation {
        TargetAllocation {
            symbol: symbol.into(),
            asset_name: symbol.into(),
            target_weight: weight,
            rationale: "core".into(),
            approved,
            proposed_by: "owner".into(),
            updated_at: 100,
            approved_at: approved.then_some(100),
        }
    }

    fn position(symbol: &str, shares: f64, price: f64, in_flight: f64) -> ActualPosition {
        ActualPosition {
            symbol: symbol.into(),
            asset_name: symbol.into(),
            shares,
            price,
            in_flight_shares: in_flight,
            lot_size: None,
        }
    }

    #[test]
    fn computes_sell_before_buy_and_ignores_unapproved_targets() {
        let positions = vec![
            position("510300", 5000.0, 4.0, 0.0), // 20,000 (40%)
            position("513100", 1000.0, 2.0, 0.0), //  2,000 ( 4%)
        ];
        // Cash = 28,000 -> total equity = 50,000
        let targets = vec![
            target("510300", 20.0, true), // overweight (-20% -> sell 2500 shares = 10,000)
            target("513100", 30.0, true), // underweight (+26% -> buy 6500 shares = 13,000)
            target("000001", 50.0, false), // unapproved -> must NOT generate action!
        ];
        let plan = compute_reconcile_plan(
            "2026-12-15",
            28_000.0,
            &positions,
            &targets,
            &BTreeSet::new(),
            ReconcilePolicy::default(),
            true,
            "prior_close",
            "estimate",
        );
        assert_eq!(plan.total_equity, 50_000.0);
        assert_eq!(plan.approved_weight_sum, 50.0);
        assert_eq!(plan.implied_cash_weight, 50.0);
        assert_eq!(plan.actual_cash_weight, 56.0);
        assert_eq!(plan.actions.len(), 2);
        assert_eq!(plan.actions[0].side, "sell");
        assert_eq!(plan.actions[0].symbol, "510300");
        assert_eq!(plan.actions[0].shares, 2500.0);
        assert_eq!(plan.actions[1].side, "buy");
        assert_eq!(plan.actions[1].symbol, "513100");
        assert_eq!(plan.actions[1].shares, 6500.0);
    }

    #[test]
    fn explains_every_skip_gate_explicitly() {
        let positions = vec![
            position("510300", 2500.0, 4.0, 0.0), // 10,000 (50% vs 51% -> deadband)
            position("513100", 1000.0, 2.0, 500.0), // in_flight -> in_flight
            position("600519", 1.0, 1500.0, 0.0), // 1,500 (7.5% vs 15% -> delta 1500 < 100 shares * 1500 -> below_one_lot)
            position("110011", 500.0, 0.0, 0.0),  // price 0 -> price_missing
        ];
        // Cash = 6,500 -> total equity = 20,000
        let targets = vec![
            target("510300", 51.0, true),
            target("513100", 20.0, true),
            target("600519", 15.0, true),
            target("110011", 10.0, true),
        ];
        let plan = compute_reconcile_plan(
            "2026-12-15",
            6_500.0,
            &positions,
            &targets,
            &BTreeSet::new(),
            ReconcilePolicy::default(),
            true,
            "prior_close",
            "estimate",
        );
        assert!(plan.actions.is_empty());
        let gates: BTreeMap<String, String> = plan
            .skipped
            .iter()
            .map(|s| (s.symbol.clone(), s.gate.clone()))
            .collect();
        assert_eq!(gates.get("510300").map(String::as_str), Some("deadband"));
        assert_eq!(gates.get("513100").map(String::as_str), Some("in_flight"));
        assert_eq!(
            gates.get("600519").map(String::as_str),
            Some("below_one_lot")
        );
        assert_eq!(
            gates.get("110011").map(String::as_str),
            Some("price_missing")
        );
    }

    #[test]
    fn tracks_real_adoption_rate_and_adverse_slippage_bps() {
        let records = vec![
            ActionRecord {
                plan_date: "2026-12-14".into(),
                symbol: "510300".into(),
                side: "buy".into(),
                status: "done".into(),
                advised_price: 4.0,
                advised_shares: 1000.0,
                advised_amount: 4000.0,
                actual_price: Some(4.02),
                actual_shares: Some(1000.0),
                slippage_bps: compute_slippage_bps("buy", 4.0, 4.02), // +50 bps
                acted_at: 200,
                note: String::new(),
            },
            ActionRecord {
                plan_date: "2026-12-14".into(),
                symbol: "513100".into(),
                side: "sell".into(),
                status: "done".into(),
                advised_price: 2.0,
                advised_shares: 500.0,
                advised_amount: 1000.0,
                actual_price: Some(2.02),
                actual_shares: Some(500.0),
                slippage_bps: compute_slippage_bps("sell", 2.0, 2.02), // -100 bps (favorable)
                acted_at: 210,
                note: String::new(),
            },
            ActionRecord {
                plan_date: "2026-12-13".into(),
                symbol: "510500".into(),
                side: "buy".into(),
                status: "skipped".into(),
                advised_price: 5.0,
                advised_shares: 200.0,
                advised_amount: 1000.0,
                actual_price: None,
                actual_shares: None,
                slippage_bps: None,
                acted_at: 100,
                note: String::new(),
            },
        ];
        let summary = compute_adoption_summary(&records);
        assert_eq!(summary.total, 3);
        assert_eq!(summary.done, 2);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.follow_through_rate, Some(66.67));
        assert_eq!(summary.avg_slippage_bps, Some(-25.0));
    }

    #[test]
    fn reconcile_guards_non_finite_inputs_dedupes_weights_and_infers_sz_and_etf_lots() {
        // Lot size inference via fees::classify covers SZ A-shares (00xxxx), 16xxxx/56xxxx/58xxxx ETFs, and OTC funds.
        assert_eq!(infer_lot_size("000001", None, 0.0), 100.0);
        assert_eq!(infer_lot_size("002594", None, 200.0), 100.0);
        assert_eq!(infer_lot_size("161725", None, 100.0), 100.0);
        assert_eq!(infer_lot_size("161725", None, 123.45), 1.0);
        assert_eq!(infer_lot_size("560010", None, 0.0), 100.0);
        assert_eq!(infer_lot_size("588000", None, 0.0), 100.0);
        assert_eq!(infer_lot_size("001799", None, 0.0), 1.0);

        // Overflowing slippage ratio returns None instead of Some(Inf).
        assert_eq!(compute_slippage_bps("buy", 1e-308, 1e308), None);

        // Duplicate approved targets must not double-count approved_weight_sum,
        // non-finite/out-of-range targets must be ignored, and NaN policy must not bypass gates.
        let positions = vec![position("510300", 2500.0, 4.0, 0.0)]; // 10,000 (50% of 20,000)
        let targets = vec![
            target("510300", 40.0, true),
            target("510300", 51.0, true), // overwrites 40.0 -> within default 2% deadband
            target("513100", f64::NAN, true),
            target("000001", f64::INFINITY, true),
            target("600519", 150.0, true),
            target("300750", -5.0, true),
        ];
        let plan = compute_reconcile_plan(
            "2026-12-15",
            10_000.0,
            &positions,
            &targets,
            &BTreeSet::new(),
            ReconcilePolicy {
                deadband_pct: f64::NAN,
                min_ticket_cny: f64::NEG_INFINITY,
            },
            false,
            "close",
            "",
        );
        assert_eq!(plan.approved_weight_sum, 51.0);
        assert!(plan.total_equity.is_finite());
        assert!(
            plan.actions.is_empty(),
            "NaN policy must fall back to default deadband"
        );
        assert!(plan
            .skipped
            .iter()
            .any(|s| s.symbol == "510300" && s.gate == "deadband"));
        assert!(plan
            .actions
            .iter()
            .all(|a| a.shares.is_finite() && a.amount.is_finite() && a.drift_pct.is_finite()));
    }
}
