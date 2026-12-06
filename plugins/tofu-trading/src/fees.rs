//! Frozen per-symbol fee policy for historical simulations. No network or clock.

use crate::SimulationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Stock,
    Etf,
    Bond,
    Fund,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeeConfidence {
    Exact,
    Fetched,
    Default,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct SellFeeRule {
    pub days: u32,
    pub rate: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FeeSchedule {
    pub symbol: String,
    pub asset_type: AssetKind,
    pub commission_rate: f64,
    pub min_commission: f64,
    pub stamp_tax_rate: f64,
    pub transfer_fee_rate: f64,
    pub buy_fee_rate: f64,
    pub sell_fee_rules: Vec<SellFeeRule>,
    pub confidence: FeeConfidence,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Fee {
    pub fee_amount: f64,
    pub fee_rate: f64,
    pub net_amount: f64,
    pub commission: f64,
    pub stamp_tax: f64,
    pub transfer_fee: f64,
    pub asset_type: AssetKind,
    pub confidence: FeeConfidence,
}

impl FeeSchedule {
    /// Frozen v1 defaults. Deployments can load product-specific schedules before a run.
    pub fn historical_default(symbol: &str) -> Self {
        Self::historical_default_for_kind(symbol, classify(symbol))
    }

    pub(crate) fn historical_default_for_kind(symbol: &str, asset_type: AssetKind) -> Self {
        let stock = asset_type == AssetKind::Stock;
        let fund = asset_type == AssetKind::Fund;
        let (confidence, source) = match asset_type {
            AssetKind::Stock => (FeeConfidence::Exact, "historical_v1_stock"),
            AssetKind::Etf => (FeeConfidence::Exact, "historical_v1_etf"),
            AssetKind::Bond => (FeeConfidence::Exact, "historical_v1_bond"),
            AssetKind::Fund => (FeeConfidence::Default, "historical_v1_fund_class_default"),
        };
        Self {
            symbol: symbol.into(),
            asset_type,
            commission_rate: if fund { 0.0 } else { 0.00025 },
            min_commission: match asset_type {
                AssetKind::Stock => 5.0,
                AssetKind::Etf | AssetKind::Bond => 0.1,
                AssetKind::Fund => 0.0,
            },
            stamp_tax_rate: if stock { 0.0005 } else { 0.0 },
            transfer_fee_rate: if stock { 0.00001 } else { 0.0 },
            buy_fee_rate: if fund { 0.0015 } else { 0.0 },
            sell_fee_rules: if fund {
                [(7, 0.015), (30, 0.005), (365, 0.0025), (730, 0.0)]
                    .into_iter()
                    .map(|(days, rate)| SellFeeRule { days, rate })
                    .collect()
            } else {
                Vec::new()
            },
            confidence,
            source: source.into(),
        }
    }

    fn validate(&self) -> Result<(), SimulationError> {
        let fields = [
            self.commission_rate,
            self.min_commission,
            self.stamp_tax_rate,
            self.transfer_fee_rate,
            self.buy_fee_rate,
        ];
        if self.symbol.is_empty()
            || fields
                .into_iter()
                .chain(self.sell_fee_rules.iter().map(|rule| rule.rate))
                .any(|rate| !rate.is_finite() || rate < 0.0)
        {
            return Err(SimulationError::InvalidSchedule);
        }
        Ok(())
    }

    pub fn fee(&self, amount: f64, side: Side, holding_days: u32) -> Result<Fee, SimulationError> {
        self.validate()?;
        if !amount.is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        if amount <= 0.0 {
            return Ok(self.result(0.0, 0.0, 0.0, 0.0, 0.0));
        }
        let (fee, commission, stamp_tax, transfer_fee) = match self.asset_type {
            AssetKind::Fund => {
                let rate = match side {
                    Side::Buy => self.buy_fee_rate,
                    Side::Sell => self
                        .sell_fee_rules
                        .iter()
                        .filter(|rule| holding_days < rule.days)
                        .min_by(|a, b| a.days.cmp(&b.days).then_with(|| a.rate.total_cmp(&b.rate)))
                        .map_or(0.0, |rule| rule.rate),
                };
                (amount * rate, 0.0, 0.0, 0.0)
            }
            AssetKind::Stock | AssetKind::Etf | AssetKind::Bond => {
                let commission = (amount * self.commission_rate).max(self.min_commission);
                let stamp_tax = if side == Side::Sell {
                    amount * self.stamp_tax_rate
                } else {
                    0.0
                };
                let transfer_fee = amount * self.transfer_fee_rate;
                (
                    commission + stamp_tax + transfer_fee,
                    commission,
                    stamp_tax,
                    transfer_fee,
                )
            }
        };
        if !fee.is_finite() || !(fee / amount).is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        Ok(self.result(amount, fee, commission, stamp_tax, transfer_fee))
    }

    fn result(
        &self,
        amount: f64,
        fee: f64,
        commission: f64,
        stamp_tax: f64,
        transfer_fee: f64,
    ) -> Fee {
        Fee {
            fee_amount: fee,
            fee_rate: if amount > 0.0 { fee / amount } else { 0.0 },
            net_amount: amount - fee,
            commission,
            stamp_tax,
            transfer_fee,
            asset_type: self.asset_type,
            confidence: self.confidence,
        }
    }
}

pub fn classify(code: &str) -> AssetKind {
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

#[derive(Default)]
pub struct FeeBook {
    schedules: BTreeMap<String, FeeSchedule>,
    zero_cost: bool,
}

impl FeeBook {
    pub fn cost_free() -> Self {
        Self {
            zero_cost: true,
            ..Self::default()
        }
    }

    pub fn set(&mut self, schedule: FeeSchedule) -> Result<(), SimulationError> {
        schedule.validate()?;
        self.schedules.insert(schedule.symbol.clone(), schedule);
        Ok(())
    }

    pub fn fee_for(
        &self,
        symbol: &str,
        amount: f64,
        side: Side,
        holding_days: u32,
    ) -> Result<Fee, SimulationError> {
        let fallback;
        let schedule = match self.schedules.get(symbol) {
            Some(schedule) => schedule,
            None => {
                fallback = FeeSchedule::historical_default(symbol);
                &fallback
            }
        };
        if !self.zero_cost {
            return schedule.fee(amount, side, holding_days);
        }
        if !amount.is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        Ok(schedule.result(amount, 0.0, 0.0, 0.0, 0.0))
    }
}
