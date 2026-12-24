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
    assert_eq!(friday.decide(buy(ETF)), DecisionOutcome::Queued);
    friday.commit();

    assert!(replay.stage(&bad_fees).is_err());
    let mut monday = replay.stage(&fees).unwrap().unwrap();
    assert_eq!(monday.view().date, date(MONDAY));
    assert!(matches!(
        monday.view().executions[0].outcome,
        ExecutionOutcome::Filled { .. }
    ));
    assert_eq!(monday.view().executions[0].symbol, STOCK);
    assert_eq!(
        monday.view().executions[1].outcome,
        ExecutionOutcome::Rejected {
            reason: Rejection::PositionLimit
        }
    );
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
