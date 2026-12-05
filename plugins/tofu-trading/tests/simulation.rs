use tofu_trading::fees::{classify, AssetKind, FeeBook, FeeConfidence, FeeSchedule, Side};
use tofu_trading::ledger::{Position, SimulationLedger};
use tofu_trading::metrics::{adjacent_returns, maximum_drawdown, sample_return_statistics};
use tofu_trading::SimulationError;

fn near(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-10, "{actual} != {expected}");
}

#[test]
fn archived_fees_preserve_stock_floors_bond_exemptions_and_fund_tiers() {
    let fees = FeeBook::default();
    assert_eq!(classify("600519"), AssetKind::Stock);
    assert_eq!(classify("001979"), AssetKind::Stock);
    assert_eq!(classify("001234"), AssetKind::Fund);
    assert_eq!(classify("510300"), AssetKind::Etf);
    assert_eq!(classify("110022"), AssetKind::Bond);

    let stock = fees.fee_for("600519", 1000.0, Side::Sell, 3).unwrap();
    near(stock.commission, 5.0);
    near(stock.stamp_tax, 0.5);
    near(stock.transfer_fee, 0.01);
    near(stock.fee_amount, 5.51);
    near(stock.net_amount, 994.49);

    let bond = fees.fee_for("110022", 1000.0, Side::Sell, 0).unwrap();
    near(bond.fee_amount, 0.25);
    near(bond.stamp_tax, 0.0);
    assert_eq!(bond.confidence, FeeConfidence::Exact);
    let fund = fees.fee_for("001234", 1000.0, Side::Sell, 6).unwrap();
    near(fund.fee_amount, 15.0);
    assert_eq!(fund.confidence, FeeConfidence::Default);
    near(
        fees.fee_for("001234", 1000.0, Side::Sell, 7)
            .unwrap()
            .fee_amount,
        5.0,
    );
    near(
        fees.fee_for("001234", 1000.0, Side::Sell, 30)
            .unwrap()
            .fee_amount,
        2.5,
    );
}

#[test]
fn admitted_fills_charge_the_same_fee_book_as_valuation_and_close_accounting() {
    let mut fees = FeeBook::default();
    let mut ledger = SimulationLedger::new(1000.0).unwrap();
    let shares = ledger.buy(&fees, "600519", 1000.0, 100.0).unwrap();
    near(shares, 9.9499);
    near(ledger.cash(), 0.0);
    near(ledger.total_fees(), 5.01);
    let position = Position {
        shares,
        buy_price: 100.0,
        current_price: None,
    };
    near(ledger.value([&position]).unwrap(), 994.99);

    let mut changed = FeeSchedule::historical_default("600519");
    changed.min_commission = 12.0;
    fees.set(changed).unwrap();
    let closing_fee = fees
        .fee_for("600519", 110.0 * shares, Side::Sell, 12)
        .unwrap();
    near(
        ledger.sell(&fees, "600519", position, 110.0, 12).unwrap(),
        10.0,
    );
    near(ledger.cash(), closing_fee.net_amount);
    near(ledger.total_fees(), 5.01 + closing_fee.fee_amount);
    assert_eq!((ledger.closed_trades(), ledger.winning_trades()), (1, 1));
}

#[test]
fn rejected_arithmetic_leaves_the_entire_ledger_unchanged() {
    let fees = FeeBook::default();
    let mut ledger = SimulationLedger::new(100.0).unwrap();
    let untouched = ledger.clone();
    assert_eq!(
        ledger.buy(&fees, "600519", 101.0, 7.0),
        Err(SimulationError::InsufficientCash)
    );
    assert_eq!(
        ledger.buy(&fees, "600519", 50.0, 0.0),
        Err(SimulationError::InvalidPrice)
    );
    assert!(ledger.buy(&fees, "600519", 1.0, 50.0).is_err());
    let bad = Position {
        shares: 1.0,
        buy_price: f64::NAN,
        current_price: None,
    };
    assert_eq!(
        ledger.sell(&fees, "600519", bad, 10.0, 1),
        Err(SimulationError::InvalidPrice)
    );
    assert_eq!(ledger, untouched);

    let free = FeeBook::cost_free();
    near(ledger.buy(&free, "600519", 100.0, 10.0).unwrap(), 10.0);
    near(ledger.total_fees(), 0.0);
}

#[test]
fn equity_reports_keep_first_ties_and_compatibility_return_policy() {
    let dates = ["day-one", "day-two", "day-three", "day-four"];
    let drawdown = maximum_drawdown(&[100.0, 100.0, 80.0, 80.0], &dates).unwrap();
    near(drawdown.fraction, 0.2);
    assert_eq!(
        (
            drawdown.peak_date,
            drawdown.trough_date,
            drawdown.periods_to_trough
        ),
        ("day-one", "day-three", 2)
    );
    let series = adjacent_returns(&[0.0, 100.0, 50.0, 100.0]).unwrap();
    assert_eq!(series, vec![0.0, -0.5, 1.0]);
    let (mean, deviation) = sample_return_statistics(&series).unwrap();
    near(mean, 1.0 / 6.0);
    near(deviation, (7.0_f64 / 12.0).sqrt());
    assert!(maximum_drawdown(&[0.0], &[]).is_err());
    assert!(adjacent_returns(&[100.0, f64::INFINITY]).is_err());
}
