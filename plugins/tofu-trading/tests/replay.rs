use chrono::NaiveDate;
use serde_json::Value;
use std::num::NonZeroUsize;
use tofu_trading::fees::{FeeBook, FeeSchedule};
use tofu_trading::market::{Bar, MarketError, MarketHistory};
use tofu_trading::replay::{
    Decision, DecisionOutcome, ExecutionOutcome, Intent, Rejection, Replay, ReplayCheckpoint,
    ReplayConfig, ReplayError, Trigger,
};
use tofu_trading::risk::{RiskBasis, RiskPolicy};

const STOCK: &str = "600519";
const ETF: &str = "510300";
const FRIDAY: &str = "2024-01-05";
const MONDAY: &str = "2024-01-08";
const TUESDAY: &str = "2024-01-09";
const WEDNESDAY: &str = "2024-01-10";

fn date(raw: &str) -> NaiveDate {
    raw.parse().unwrap()
}

fn bar(symbol: &str, day: &str, open: Option<f64>, close: f64) -> Bar {
    Bar {
        symbol: symbol.into(),
        date: date(day),
        open,
        close: Some(close),
    }
}

fn config(end: &str) -> ReplayConfig {
    ReplayConfig {
        start_date: date(FRIDAY),
        end_date: date(end),
        initial_capital: 1000.0,
        max_positions: 4,
        max_position_pct: 30.0,
        min_confidence: 50.0,
        step_days: NonZeroUsize::MIN,
        risk: RiskPolicy::Fixed {
            stop_loss_pct: 99.0,
            take_profit_pct: 999.0,
        },
    }
}

fn decision(symbol: &str, intent: Intent) -> Decision {
    Decision {
        symbol: symbol.into(),
        intent,
        confidence: 80.0,
        reason: "fixture".into(),
    }
}

fn buy(symbol: &str) -> Decision {
    decision(symbol, Intent::Buy { amount: 999.0 })
}

fn rejected(reason: Rejection) -> DecisionOutcome {
    DecisionOutcome::Rejected { reason }
}

#[test]
fn decisions_fill_at_the_next_symbols_open_and_use_the_actual_exit_direction() {
    let fees = FeeBook::cost_free();
    let data = MarketHistory::new([
        bar(STOCK, TUESDAY, Some(12.0), 21.0),
        bar(STOCK, FRIDAY, Some(9.0), 10.0),
        bar(STOCK, MONDAY, Some(15.0), 17.0),
    ])
    .unwrap();
    let mut replay = Replay::new(&data, config(TUESDAY)).unwrap();

    let mut friday = replay.stage(&fees).unwrap().unwrap();
    assert_eq!(friday.view().cash, 1000.0);
    assert_eq!(friday.decide(buy(STOCK)), DecisionOutcome::Queued);
    assert_eq!(friday.decide(buy(STOCK)), rejected(Rejection::PendingOrder));
    assert!(friday.view().executions.is_empty());
    assert!(friday.view().holdings.is_empty());
    friday.commit();

    let mut monday = replay.stage(&fees).unwrap().unwrap();
    let fill = &monday.view().executions[0];
    assert_eq!(
        (fill.decision_date, fill.date),
        (date(FRIDAY), date(MONDAY))
    );
    assert_eq!(
        fill.outcome,
        ExecutionOutcome::Filled {
            price: 15.0,
            shares: 20.0,
            fee: 0.0,
            realized_pnl_pct: None,
        }
    );
    assert_eq!(monday.view().equity, 1_040.0);
    assert_eq!(
        monday.decide(decision(STOCK, Intent::Sell)),
        DecisionOutcome::Queued
    );
    monday.commit();

    let mut tuesday = replay.stage(&fees).unwrap().unwrap();
    let view = tuesday.view();
    assert_eq!(
        view.executions[0].outcome,
        ExecutionOutcome::Filled {
            price: 12.0,
            shares: 20.0,
            fee: 0.0,
            realized_pnl_pct: Some(-20.0),
        }
    );
    assert_eq!(
        (view.cash, view.closed_trades, view.winning_trades),
        (940.0, 1, 0)
    );
    assert_eq!(tuesday.decide(buy(STOCK)), rejected(Rejection::NoNextBar));
    tuesday.commit();
    assert!(replay.stage(&fees).unwrap().is_none());
}

#[test]
fn missing_open_does_not_fill_at_close_or_at_a_later_open() {
    let fees = FeeBook::cost_free();
    let data = MarketHistory::new([
        bar(STOCK, FRIDAY, Some(10.0), 10.0),
        bar(STOCK, MONDAY, None, 11.0),
        bar(STOCK, TUESDAY, Some(12.0), 12.0),
    ])
    .unwrap();
    let mut replay = Replay::new(&data, config(TUESDAY)).unwrap();
    let mut day = replay.stage(&fees).unwrap().unwrap();
    day.decide(buy(STOCK));
    day.commit();
    let monday = replay.stage(&fees).unwrap().unwrap().commit();
    assert_eq!(
        monday.executions[0].outcome,
        ExecutionOutcome::Rejected {
            reason: Rejection::NoOpeningPrice
        }
    );
    let tuesday = replay.stage(&fees).unwrap().unwrap().commit();
    assert!(tuesday.executions.is_empty());
    assert_eq!(tuesday.equity, 1_000.0);
}

#[test]
fn failed_or_abandoned_days_preserve_orders_and_recheck_position_limits_at_fill() {
    let fees = FeeBook::cost_free();
    let mut bad_fees = FeeBook::default();
    let mut schedule = FeeSchedule::historical_default(STOCK);
    schedule.min_commission = 1000.0;
    bad_fees.set(schedule).unwrap();
    let data = MarketHistory::new([STOCK, ETF].into_iter().flat_map(|symbol| {
        [
            bar(symbol, FRIDAY, Some(10.0), 10.0),
            bar(symbol, MONDAY, Some(12.0), 12.0),
            bar(symbol, TUESDAY, Some(13.0), 13.0),
        ]
    }))
    .unwrap();
    let mut configuration = config(TUESDAY);
    configuration.max_positions = 1;
    configuration.step_days = NonZeroUsize::new(2).unwrap();
    let mut replay = Replay::new(&data, configuration).unwrap();

    let mut abandoned = replay.stage(&fees).unwrap().unwrap();
    abandoned.decide(buy(ETF));
    drop(abandoned);
    let mut friday = replay.stage(&fees).unwrap().unwrap();
    assert_eq!(friday.decide(buy(STOCK)), DecisionOutcome::Queued);
    assert_eq!(friday.decide(buy(ETF)), rejected(Rejection::PositionLimit));
    friday.commit();

    assert!(replay.stage(&bad_fees).is_err());
    let mut monday = replay.stage(&fees).unwrap().unwrap();
    assert_eq!(monday.view().date, date(MONDAY));
    assert_eq!(monday.view().executions.len(), 1);
    assert!(matches!(
        monday.view().executions[0].outcome,
        ExecutionOutcome::Filled { .. }
    ));
    assert_eq!(monday.view().executions[0].symbol, STOCK);
    assert_eq!(
        monday.decide(decision(STOCK, Intent::Sell)),
        rejected(Rejection::BetweenDecisionDates)
    );
    assert!(monday.liquidate(&fees).is_err());
    monday.commit();

    let mut tuesday = replay.stage(&fees).unwrap().unwrap();
    tuesday.liquidate(&fees).unwrap();
    let tuesday = tuesday.commit();
    assert!(tuesday.holdings.is_empty());
    assert_eq!(tuesday.executions[0].trigger, Trigger::FinalLiquidation);
    assert_eq!(tuesday.cash, 1025.0);
}

#[test]
fn risk_breach_uses_only_seen_marks_and_next_open_can_reverse_the_outcome() {
    let data = MarketHistory::new([
        bar(STOCK, FRIDAY, Some(10.0), 10.0),
        bar(STOCK, MONDAY, Some(10.0), 12.0),
        bar(STOCK, TUESDAY, Some(8.0), 100.0),
        bar(STOCK, WEDNESDAY, Some(90.0), 0.1),
    ])
    .unwrap();
    let fees = FeeBook::cost_free();
    let mut configuration = config(WEDNESDAY);
    configuration.risk = RiskPolicy::Adaptive {
        fallback_stop_loss_pct: 5.0,
        take_profit_pct: 10.0,
        sigma_factor: 2.0,
        min_stop_loss_pct: 3.0,
        max_stop_loss_pct: 25.0,
    };
    let mut replay = Replay::new(&data, configuration).unwrap();
    let mut friday = replay.stage(&fees).unwrap().unwrap();
    friday.decide(buy(STOCK));
    friday.commit();
    let mut monday = replay.stage(&fees).unwrap().unwrap();
    let risk = &monday.view().risk_orders[0];
    assert_eq!(risk.breach.basis, RiskBasis::TakeProfit);
    assert_eq!(risk.breach.close, 12.0);
    assert_eq!(risk.outcome, DecisionOutcome::Queued);
    assert_eq!(
        monday.decide(decision(STOCK, Intent::Sell)),
        rejected(Rejection::PendingOrder)
    );
    monday.commit();

    let tuesday = replay.stage(&fees).unwrap().unwrap().commit();
    assert_eq!(tuesday.executions[0].trigger, Trigger::TakeProfit);
    assert_eq!(
        tuesday.executions[0].outcome,
        ExecutionOutcome::Filled {
            price: 8.0,
            shares: 30.0,
            fee: 0.0,
            realized_pnl_pct: Some(-20.0),
        }
    );
    assert_eq!(tuesday.winning_trades, 0);
}

#[test]
fn market_archive_rejects_duplicates_and_invalid_prices() {
    let first = bar(STOCK, FRIDAY, Some(10.0), 10.0);
    assert!(matches!(
        MarketHistory::new([first.clone(), first]),
        Err(MarketError::DuplicateBar { .. })
    ));
    assert!(matches!(
        MarketHistory::new([bar(STOCK, FRIDAY, Some(f64::NAN), 10.0)]),
        Err(MarketError::InvalidPrice { .. })
    ));
}

#[test]
fn adaptive_stop_ignores_later_quotes_and_uses_the_completed_holding_horizon() {
    use chrono::Days;

    let friday = date(FRIDAY);
    let before = (1..=20).map(|offset| Bar {
        date: friday.checked_sub_days(Days::new(offset)).unwrap(),
        symbol: STOCK.into(),
        open: None,
        close: Some(if offset % 2 == 0 { 10.0 } else { 10.4 }),
    });
    let observed = [
        bar(STOCK, FRIDAY, Some(10.0), 10.0),
        bar(STOCK, MONDAY, Some(10.0), 10.0),
        bar(STOCK, TUESDAY, Some(10.0), 9.2),
        bar(STOCK, WEDNESDAY, Some(11.0), 12.0),
    ];
    let after = (1..=30).map(|offset| Bar {
        date: date(WEDNESDAY).checked_add_days(Days::new(offset)).unwrap(),
        symbol: STOCK.into(),
        open: None,
        close: Some(if offset % 2 == 0 { 100.0 } else { 1.0 }),
    });
    let history = MarketHistory::new(before.chain(observed).chain(after)).unwrap();
    let mut configuration = config(WEDNESDAY);
    configuration.risk = RiskPolicy::Adaptive {
        fallback_stop_loss_pct: 2.0,
        take_profit_pct: 999.0,
        sigma_factor: 1.0,
        min_stop_loss_pct: 3.0,
        max_stop_loss_pct: 25.0,
    };
    let fees = FeeBook::cost_free();
    let mut replay = Replay::new(&history, configuration).unwrap();
    let mut friday = replay.stage(&fees).unwrap().unwrap();
    friday.decide(buy(STOCK));
    friday.commit();
    let monday = replay.stage(&fees).unwrap().unwrap().commit();
    assert!(monday.risk_orders.is_empty());

    let tuesday = replay.stage(&fees).unwrap().unwrap().commit();
    let stop = &tuesday.risk_orders[0];
    assert_eq!(stop.breach.basis, RiskBasis::AdaptiveStop);
    assert_eq!(stop.breach.holding_bars, 1);
    assert!((3.0..8.0).contains(&stop.breach.threshold_pct));
    assert_eq!(stop.outcome, DecisionOutcome::Queued);

    let wednesday = replay.stage(&fees).unwrap().unwrap().commit();
    assert_eq!(wednesday.executions[0].trigger, Trigger::StopLoss);
    assert_eq!(wednesday.winning_trades, 1);
}

#[test]
fn redemption_fee_uses_days_between_actual_fills() {
    const FUND: &str = "001234";
    let next_monday = "2024-01-15";
    let data = MarketHistory::new([
        bar(FUND, FRIDAY, Some(10.0), 10.0),
        bar(FUND, MONDAY, Some(10.0), 10.0),
        bar(FUND, next_monday, Some(10.0), 10.0),
    ])
    .unwrap();
    let mut replay = Replay::new(&data, config(next_monday)).unwrap();
    let fees = FeeBook::default();

    let mut friday = replay.stage(&fees).unwrap().unwrap();
    friday.decide(buy(FUND));
    friday.commit();
    let mut monday = replay.stage(&fees).unwrap().unwrap();
    let shares = monday.view().holdings[FUND].shares;
    monday.decide(decision(FUND, Intent::Sell));
    monday.commit();

    let end = replay.stage(&fees).unwrap().unwrap().commit();
    let ExecutionOutcome::Filled { fee, price, .. } = end.executions[0].outcome else {
        panic!("scheduled redemption did not fill");
    };
    let expected = price * shares * 0.005;
    assert!((fee - expected).abs() < 1e-10);
    assert_eq!(end.executions[0].decision_date, date(MONDAY));
    assert_eq!(end.executions[0].date, date(next_monday));
}

#[test]
fn resumed_frontier_executes_the_exact_pending_next_open_once() {
    let bars = [
        bar(STOCK, FRIDAY, Some(10.0), 10.0),
        bar(STOCK, MONDAY, Some(15.0), 18.0),
        bar(STOCK, TUESDAY, Some(20.0), 20.0),
    ];
    let data = MarketHistory::new(bars.clone()).unwrap();
    let same_bars = MarketHistory::new(bars.into_iter().rev()).unwrap();
    let mut configuration = config(TUESDAY);
    configuration.step_days = NonZeroUsize::new(2).unwrap();
    let book = FeeBook::cost_free();
    let mut original = Replay::new(&data, configuration.clone()).unwrap();

    let mut friday = original.stage(&book).unwrap().unwrap();
    assert_eq!(friday.decide(buy(STOCK)), DecisionOutcome::Queued);
    let bytes = serde_json::to_vec(&friday.checkpoint().unwrap()).unwrap();
    drop(friday);
    let checkpoint: ReplayCheckpoint = serde_json::from_slice(&bytes).unwrap();
    let mut resumed = Replay::resume(&same_bars, configuration.clone(), checkpoint).unwrap();
    let monday = resumed.stage(&book).unwrap().unwrap().commit();
    assert_eq!(monday.date, date(MONDAY));
    assert!(!monday.is_decision_day);
    assert_eq!(monday.executions.len(), 1);
    assert_eq!(monday.holdings[STOCK].buy_price, 15.0);
    let tuesday = resumed.stage(&book).unwrap().unwrap().commit();
    assert!(tuesday.is_decision_day);
    assert!(tuesday.executions.is_empty());

    let changed = MarketHistory::new([
        bar(STOCK, FRIDAY, Some(10.0), 10.0),
        bar(STOCK, MONDAY, Some(16.0), 18.0),
        bar(STOCK, TUESDAY, Some(20.0), 20.0),
    ])
    .unwrap();
    let checkpoint = serde_json::from_slice(&bytes).unwrap();
    assert!(matches!(
        Replay::resume(&changed, configuration.clone(), checkpoint),
        Err(ReplayError::InvalidCheckpoint)
    ));
    let mut malformed: Value = serde_json::from_slice(&bytes).unwrap();
    malformed["settled_through"] = serde_json::json!(MONDAY);
    assert!(matches!(
        Replay::resume(
            &data,
            configuration,
            serde_json::from_value(malformed).unwrap()
        ),
        Err(ReplayError::InvalidCheckpoint)
    ));
}

#[test]
fn crashed_stock_stop_loss_and_final_liquidation_settle_below_min_commission() {
    let fees = FeeBook::default();
    // Buy STOCK at 100.0 with almost all cash (min_commission=5.0), then stock crashes to 0.1
    // so gross proceeds (~0.945) are well below min_commission (5.0) while cash is near zero.
    let data = MarketHistory::new([
        bar(STOCK, FRIDAY, Some(100.0), 100.0),
        bar(STOCK, MONDAY, Some(100.0), 0.1),
        bar(STOCK, TUESDAY, Some(0.1), 0.1),
    ])
    .unwrap();
    let mut cfg = config(TUESDAY);
    cfg.initial_capital = 1000.0;
    cfg.max_position_pct = 100.0;
    cfg.risk = RiskPolicy::Fixed {
        stop_loss_pct: 50.0,
        take_profit_pct: 999.0,
    };

    // Case 1: Stop-loss exit on crashed stock with 0 cash remaining after buying max spendable.
    // Spendable is 950 -> leaves 50 cash; use a higher min_commission (100.0) so fee > gross + cash.
    let mut strict_fees = FeeBook::default();
    let mut sched = FeeSchedule::historical_default(STOCK);
    sched.min_commission = 80.0;
    strict_fees.set(sched).unwrap();

    let mut replay = Replay::new(&data, cfg.clone()).unwrap();
    let mut friday = replay.stage(&strict_fees).unwrap().unwrap();
    assert_eq!(
        friday.decide(decision(STOCK, Intent::Buy { amount: 950.0 })),
        DecisionOutcome::Queued
    );
    friday.commit();

    let monday = replay.stage(&strict_fees).unwrap().unwrap().commit();
    assert_eq!(monday.cash, 50.0);
    assert_eq!(monday.risk_orders.len(), 1);
    assert_eq!(monday.risk_orders[0].outcome, DecisionOutcome::Queued);

    // Next open fills stop-loss at 0.1 (gross ~0.87 << min_commission 80.0 > cash 50.0).
    // Must cap fee at gross proceeds instead of aborting with InsufficientCash!
    let tuesday = replay.stage(&strict_fees).unwrap().unwrap().commit();
    assert_eq!(tuesday.executions.len(), 1);
    assert_eq!(tuesday.executions[0].trigger, Trigger::StopLoss);
    assert!(matches!(
        tuesday.executions[0].outcome,
        ExecutionOutcome::Filled { fee, .. } if fee > 0.0 && fee < 1.0
    ));
    assert!(tuesday.cash >= 50.0);
    assert_eq!(tuesday.closed_trades, 1);

    // Case 2: FinalLiquidation on crashed stock when stop-loss does not trigger before end_date.
    let mut no_stop = cfg;
    no_stop.end_date = date(MONDAY);
    no_stop.risk = RiskPolicy::Fixed {
        stop_loss_pct: 99.99,
        take_profit_pct: 999.0,
    };
    let mut replay2 = Replay::new(&data, no_stop).unwrap();
    let mut f2 = replay2.stage(&strict_fees).unwrap().unwrap();
    assert_eq!(
        f2.decide(decision(STOCK, Intent::Buy { amount: 950.0 })),
        DecisionOutcome::Queued
    );
    f2.commit();

    let mut m2 = replay2.stage(&strict_fees).unwrap().unwrap();
    m2.liquidate(&strict_fees).unwrap();
    let m2 = m2.commit();
    assert!(m2.holdings.is_empty());
    assert_eq!(
        m2.executions.last().unwrap().trigger,
        Trigger::FinalLiquidation
    );
    assert!(m2.cash >= 50.0);
    assert_eq!(m2.closed_trades, 1);
    // Keep default fees exercised as well on tiny 100.0 initial capital crash.
    let _ = fees;
}

#[test]
fn risk_stops_evaluate_on_non_decision_days_when_step_days_exceeds_one() {
    let fees = FeeBook::cost_free();
    let data = MarketHistory::new([
        bar(STOCK, FRIDAY, Some(10.0), 10.0),
        bar(STOCK, MONDAY, Some(10.0), 8.0), // non-decision day when step_days = 3 -> -20% stop breach!
        bar(STOCK, TUESDAY, Some(8.0), 8.0), // fills stop-loss on Tuesday open
        bar(STOCK, WEDNESDAY, Some(8.0), 8.0),
    ])
    .unwrap();
    let mut cfg = config(WEDNESDAY);
    cfg.step_days = NonZeroUsize::new(3).unwrap();
    cfg.risk = RiskPolicy::Fixed {
        stop_loss_pct: 10.0,
        take_profit_pct: 50.0,
    };

    let mut replay = Replay::new(&data, cfg).unwrap();
    let mut friday = replay.stage(&fees).unwrap().unwrap();
    assert!(friday.view().is_decision_day);
    assert_eq!(friday.decide(buy(STOCK)), DecisionOutcome::Queued);
    friday.commit();

    // Monday is NOT a decision day (day_index=1, step_days=3), yet stop-loss MUST trigger!
    let monday = replay.stage(&fees).unwrap().unwrap().commit();
    assert!(!monday.is_decision_day);
    assert_eq!(monday.risk_orders.len(), 1);
    assert_eq!(monday.risk_orders[0].breach.basis, RiskBasis::FixedStop);
    assert_eq!(monday.risk_orders[0].outcome, DecisionOutcome::Queued);

    // Tuesday open executes the stop-loss exit cleanly.
    let tuesday = replay.stage(&fees).unwrap().unwrap().commit();
    assert_eq!(tuesday.executions.len(), 1);
    assert_eq!(tuesday.executions[0].trigger, Trigger::StopLoss);
    assert!(tuesday.holdings.is_empty());
}

#[test]
fn same_day_multi_buy_admission_enforces_max_positions_and_reserved_cash() {
    const BOND: &str = "110059";
    const FUND: &str = "001234";
    let fees = FeeBook::cost_free();
    let data = MarketHistory::new([STOCK, ETF, BOND, FUND].into_iter().flat_map(|symbol| {
        [
            bar(symbol, FRIDAY, Some(10.0), 10.0),
            bar(symbol, MONDAY, Some(10.0), 10.0),
        ]
    }))
    .unwrap();

    // 1. max_positions = 2: third distinct same-day Buy is rejected immediately.
    let mut pos_cfg = config(MONDAY);
    pos_cfg.max_positions = 2;
    pos_cfg.max_position_pct = 30.0;
    let mut replay = Replay::new(&data, pos_cfg).unwrap();
    let mut friday = replay.stage(&fees).unwrap().unwrap();
    assert_eq!(friday.decide(buy(STOCK)), DecisionOutcome::Queued);
    assert_eq!(friday.decide(buy(ETF)), DecisionOutcome::Queued);
    assert_eq!(friday.decide(buy(BOND)), rejected(Rejection::PositionLimit));
    friday.commit();

    // 2. Reserved cash: initial_capital = 1000, max_position_pct = 100, max_positions = 4.
    // Order 1 (600) -> projected cash 400 (spendable 380).
    // Order 2 (350) -> projected cash 50 (spendable 47.5 < 100 minimum).
    // Order 3 (200) -> rejected immediately with InsufficientCash!
    // Rejected buy (missing symbol with NoNextBar) must NOT consume slot or cash.
    let mut cash_cfg = config(MONDAY);
    cash_cfg.max_positions = 4;
    cash_cfg.max_position_pct = 100.0;
    let mut replay2 = Replay::new(&data, cash_cfg).unwrap();
    let mut f2 = replay2.stage(&fees).unwrap().unwrap();
    assert_eq!(
        f2.decide(decision("MISSING", Intent::Buy { amount: 900.0 })),
        rejected(Rejection::NoNextBar)
    );
    assert_eq!(
        f2.decide(decision(STOCK, Intent::Buy { amount: 600.0 })),
        DecisionOutcome::Queued
    );
    assert_eq!(
        f2.decide(decision(ETF, Intent::Buy { amount: 350.0 })),
        DecisionOutcome::Queued
    );
    assert_eq!(
        f2.decide(decision(BOND, Intent::Buy { amount: 200.0 })),
        rejected(Rejection::InsufficientCash)
    );
    f2.commit();

    let monday = replay2.stage(&fees).unwrap().unwrap().commit();
    assert_eq!(monday.executions.len(), 2);
    assert!(matches!(
        monday.executions[0].outcome,
        ExecutionOutcome::Filled { .. }
    ));
    assert!(matches!(
        monday.executions[1].outcome,
        ExecutionOutcome::Filled { .. }
    ));
}
