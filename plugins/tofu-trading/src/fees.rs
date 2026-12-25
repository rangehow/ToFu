//! Frozen per-symbol fee policy for historical simulations. No network or clock.

use crate::SimulationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use tofu_contracts::trading_reconcile::AssetKind;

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

impl Fee {
    /// Cap total fees at gross proceeds so closing or force-liquidating a
    /// crashed position never yields negative net proceeds (`net_amount >= 0.0`).
    pub(crate) fn capped_to_proceeds(mut self, gross: f64) -> Self {
        if !gross.is_finite() || gross <= 0.0 {
            self.fee_amount = 0.0;
            self.fee_rate = 0.0;
            self.net_amount = 0.0;
            self.commission = 0.0;
            self.stamp_tax = 0.0;
            self.transfer_fee = 0.0;
            return self;
        }
        if self.fee_amount <= gross {
            return self;
        }
        let statutory = self.stamp_tax + self.transfer_fee;
        if self.commission > 0.0 && statutory <= gross {
            self.commission = (gross - statutory).max(0.0);
        } else if statutory > gross {
            let scale = gross / statutory;
            self.commission = 0.0;
            self.stamp_tax *= scale;
            self.transfer_fee *= scale;
        }
        self.fee_amount = gross;
        self.fee_rate = 1.0;
        self.net_amount = 0.0;
        self
    }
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
    tofu_contracts::trading_reconcile::classify_symbol(code)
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
        schedule.validate()?;
        if !amount.is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        if amount <= 0.0 {
            return Ok(schedule.result(0.0, 0.0, 0.0, 0.0, 0.0));
        }
        Ok(schedule.result(amount, 0.0, 0.0, 0.0, 0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn classify_covers_all_a_share_prefixes_and_fund_fallbacks() {
        for stock in [
            "600519", "688981", "000001", "002594", "001872", "001979", "300750", "301269",
        ] {
            assert_eq!(classify(stock), AssetKind::Stock, "symbol {stock}");
        }
        for etf in ["510300", "159915", "161725"] {
            assert_eq!(classify(etf), AssetKind::Etf, "symbol {etf}");
        }
        for bond in ["110059", "123044"] {
            assert_eq!(classify(bond), AssetKind::Bond, "symbol {bond}");
        }
        // Non-stock 0010..0017, 302xxx, wrong length, non-digits all default to Fund.
        for fund in [
            "001799", "001000", "302001", "00001", "6005190", "60051A", "AAPL", "",
        ] {
            assert_eq!(classify(fund), AssetKind::Fund, "symbol {fund}");
        }
    }

    #[test]
    fn stock_etf_and_bond_fees_enforce_min_commission_floors_and_side_taxes() {
        // Stock: min_commission=5.0, commission_rate=0.00025, stamp_tax=0.0005 (sell only), transfer=0.00001.
        let stock = FeeSchedule::historical_default("600519");
        assert_eq!(stock.asset_type, AssetKind::Stock);
        assert_eq!(stock.confidence, FeeConfidence::Exact);

        let small_buy = stock.fee(1_000.0, Side::Buy, 0).expect("small stock buy");
        approx(small_buy.commission, 5.0);
        approx(small_buy.stamp_tax, 0.0);
        approx(small_buy.transfer_fee, 0.01);
        approx(small_buy.fee_amount, 5.01);
        approx(small_buy.net_amount, 994.99);
        approx(small_buy.fee_rate, 5.01 / 1_000.0);

        let large_sell = stock
            .fee(100_000.0, Side::Sell, 10)
            .expect("large stock sell");
        approx(large_sell.commission, 25.0);
        approx(large_sell.stamp_tax, 50.0);
        approx(large_sell.transfer_fee, 1.0);
        approx(large_sell.fee_amount, 76.0);
        approx(large_sell.net_amount, 99_924.0);

        // ETF & Bond: min_commission=0.1, zero stamp tax and zero transfer fee on both sides.
        for (symbol, expected_kind) in [("510300", AssetKind::Etf), ("110059", AssetKind::Bond)] {
            let sched = FeeSchedule::historical_default(symbol);
            assert_eq!(sched.asset_type, expected_kind);
            let floor_hit = sched.fee(100.0, Side::Sell, 1).expect("floor hit");
            approx(floor_hit.commission, 0.1);
            approx(floor_hit.stamp_tax, 0.0);
            approx(floor_hit.transfer_fee, 0.0);
            approx(floor_hit.fee_amount, 0.1);

            let above_floor = sched.fee(10_000.0, Side::Buy, 0).expect("above floor");
            approx(above_floor.commission, 2.5);
            approx(above_floor.fee_amount, 2.5);
        }
    }

    #[test]
    fn fund_redemption_respects_exact_holding_day_tier_boundaries_and_rule_tiebreaks() {
        let fund = FeeSchedule::historical_default("001799");
        assert_eq!(fund.asset_type, AssetKind::Fund);
        assert_eq!(fund.confidence, FeeConfidence::Default);

        // Buy uses flat buy_fee_rate (0.0015).
        let buy = fund.fee(10_000.0, Side::Buy, 0).expect("fund buy");
        approx(buy.fee_amount, 15.0);
        approx(buy.commission, 0.0);

        // Default redemption tiers: <7d: 1.5%, <30d: 0.5%, <365d: 0.25%, >=365d: 0%.
        let expected_tiers = [
            (0, 0.015),
            (6, 0.015),
            (7, 0.005),
            (29, 0.005),
            (30, 0.0025),
            (364, 0.0025),
            (365, 0.0),
            (729, 0.0),
            (730, 0.0),
            (1_000, 0.0),
        ];
        for (days, expected_rate) in expected_tiers {
            let fee = fund.fee(10_000.0, Side::Sell, days).expect("fund sell");
            approx(fee.fee_rate, expected_rate);
            approx(fee.fee_amount, 10_000.0 * expected_rate);
        }

        // Unsorted rules with duplicate day boundary choose smallest matching day and lowest rate.
        let mut custom = fund;
        custom.sell_fee_rules = vec![
            SellFeeRule {
                days: 30,
                rate: 0.005,
            },
            SellFeeRule {
                days: 7,
                rate: 0.02,
            },
            SellFeeRule {
                days: 7,
                rate: 0.01,
            },
        ];
        let tied = custom.fee(1_000.0, Side::Sell, 3).expect("tied tier");
        approx(tied.fee_rate, 0.01);
    }

    #[test]
    fn fee_and_schedule_validation_reject_non_finite_negative_and_empty_inputs() {
        let stock = FeeSchedule::historical_default("600519");

        // Zero and negative finite amounts yield zero fee with zero rate.
        for non_pos in [0.0, -0.0, -500.0] {
            let zero = stock.fee(non_pos, Side::Buy, 0).expect("non-positive");
            approx(zero.fee_amount, 0.0);
            approx(zero.fee_rate, 0.0);
            approx(zero.net_amount, 0.0);
        }

        // NaN and +/-Inf return InvalidAmount; rate * amount overflowing f64 also returns InvalidAmount.
        for bad_amount in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                stock.fee(bad_amount, Side::Sell, 0),
                Err(SimulationError::InvalidAmount)
            );
        }
        let mut high_rate = stock.clone();
        high_rate.commission_rate = 2.0;
        assert_eq!(
            high_rate.fee(f64::MAX, Side::Buy, 0),
            Err(SimulationError::InvalidAmount)
        );

        // Invalid schedule fields return InvalidSchedule via both FeeSchedule::fee and FeeBook::set.
        let mut bad_empty = stock.clone();
        bad_empty.symbol.clear();
        let mut bad_neg_comm = stock.clone();
        bad_neg_comm.commission_rate = -0.001;
        let mut bad_nan_floor = stock.clone();
        bad_nan_floor.min_commission = f64::NAN;
        let mut bad_inf_rule = FeeSchedule::historical_default("001799");
        bad_inf_rule.sell_fee_rules.push(SellFeeRule {
            days: 14,
            rate: f64::INFINITY,
        });

        let mut book = FeeBook::default();
        for invalid in [bad_empty, bad_neg_comm, bad_nan_floor, bad_inf_rule] {
            assert_eq!(
                invalid.fee(1_000.0, Side::Buy, 0),
                Err(SimulationError::InvalidSchedule)
            );
            assert_eq!(book.set(invalid), Err(SimulationError::InvalidSchedule));
        }

        // Cost-free book zeros fees while still validating schedules, rejecting non-finite amounts, and clamping <= 0.
        let free = FeeBook::cost_free();
        let zeroed = free
            .fee_for("600519", 50_000.0, Side::Sell, 1)
            .expect("cost free");
        approx(zeroed.fee_amount, 0.0);
        approx(zeroed.net_amount, 50_000.0);
        let neg_free = free
            .fee_for("600519", -250.0, Side::Buy, 0)
            .expect("cost free negative clamped");
        approx(neg_free.fee_amount, 0.0);
        approx(neg_free.net_amount, 0.0);
        assert_eq!(
            free.fee_for("", 1_000.0, Side::Buy, 0),
            Err(SimulationError::InvalidSchedule)
        );
        assert_eq!(
            free.fee_for("600519", f64::NAN, Side::Buy, 0),
            Err(SimulationError::InvalidAmount)
        );
    }

    #[test]
    fn capped_to_proceeds_bounds_shortfall_without_altering_normal_sells() {
        let stock = FeeSchedule::historical_default("600519");

        // Normal sell (fee <= gross) is unchanged bit-for-bit.
        let normal = stock.fee(1_000.0, Side::Sell, 5).expect("normal sell");
        assert_eq!(normal.clone().capped_to_proceeds(1_000.0), normal);

        // Crashed stock sell (gross 1.0 < min_commission 5.0) caps fee at gross so net_amount == 0.0.
        let crashed = stock
            .fee(1.0, Side::Sell, 5)
            .expect("crashed sell")
            .capped_to_proceeds(1.0);
        approx(crashed.fee_amount, 1.0);
        approx(crashed.net_amount, 0.0);
        approx(crashed.fee_rate, 1.0);
        approx(
            crashed.commission + crashed.stamp_tax + crashed.transfer_fee,
            1.0,
        );
    }
}
