//! Ordered historical replay. Opening fills settle before a day's close is
//! visible to a decision maker. A staged day can be abandoned without mutation.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroUsize;

use crate::fees::{FeeBook, Side};
use crate::ledger::{Position, SimulationLedger};
use crate::market::MarketHistory;
use crate::risk::{Breach, RiskBasis, RiskPolicy};
use crate::SimulationError;

mod checkpoint;
pub use checkpoint::ReplayCheckpoint;

// The original simulator reserves five percent of remaining cash and declines
// orders below 100 after applying portfolio limits.
const HISTORICAL_SPENDABLE_CASH: f64 = 0.95;
const HISTORICAL_MINIMUM_ORDER: f64 = 100.0;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayConfig {
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub initial_capital: f64,
    pub max_positions: usize,
    pub max_position_pct: f64,
    pub min_confidence: f64,
    pub step_days: NonZeroUsize,
    pub risk: RiskPolicy,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Intent {
    Buy { amount: f64 },
    Sell,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub symbol: String,
    pub intent: Intent,
    pub confidence: f64,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    BetweenDecisionDates,
    InvalidSymbol,
    InvalidConfidence,
    LowConfidence,
    InvalidAmount,
    AlreadyHeld,
    NoPosition,
    PositionLimit,
    PendingOrder,
    InsufficientCash,
    NoNextBar,
    NoOpeningPrice,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DecisionOutcome {
    Queued,
    Rejected { reason: Rejection },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Decision,
    StopLoss,
    TakeProfit,
    FinalLiquidation,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RiskOrder {
    pub symbol: String,
    pub breach: Breach,
    pub outcome: DecisionOutcome,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Execution {
    pub decision_date: NaiveDate,
    pub date: NaiveDate,
    pub symbol: String,
    pub side: Side,
    pub trigger: Trigger,
    pub reason: String,
    pub outcome: ExecutionOutcome,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExecutionOutcome {
    Filled {
        price: f64,
        shares: f64,
        fee: f64,
        realized_pnl_pct: Option<f64>,
    },
    Rejected {
        reason: Rejection,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Holding {
    pub shares: f64,
    pub buy_price: f64,
    pub bought_on: NaiveDate,
    pub last_mark: f64,
    pub holding_bars: u32,
}

impl Holding {
    fn position(self) -> Position {
        Position {
            shares: self.shares,
            buy_price: self.buy_price,
            current_price: Some(self.last_mark),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingOrder {
    decided_on: NaiveDate,
    symbol: String,
    intent: Intent,
    trigger: Trigger,
    reason: String,
}

#[derive(Clone)]
struct State {
    ledger: SimulationLedger,
    holdings: BTreeMap<String, Holding>,
    pending: BTreeMap<NaiveDate, Vec<PendingOrder>>,
    unresolved: BTreeSet<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReplayError {
    InvalidConfig,
    NoTradingDates,
    BeforeLastDay,
    InvalidCheckpoint,
    Accounting(SimulationError),
}

impl From<SimulationError> for ReplayError {
    fn from(error: SimulationError) -> Self {
        Self::Accounting(error)
    }
}

impl fmt::Display for ReplayError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig => write!(output, "Invalid historical replay configuration"),
            Self::NoTradingDates => write!(output, "Historical replay window contains no bars"),
            Self::BeforeLastDay => {
                write!(output, "Liquidation requires the last day of the replay")
            }
            Self::InvalidCheckpoint => {
                write!(output, "Replay checkpoint is invalid for these inputs")
            }
            Self::Accounting(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for ReplayError {}

pub struct Replay<'a> {
    market: &'a MarketHistory,
    config: ReplayConfig,
    next_date: Option<NaiveDate>,
    day_index: usize,
    state: State,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct DaySettlement {
    pub date: NaiveDate,
    pub is_decision_day: bool,
    pub cash: f64,
    pub equity: f64,
    pub total_fees: f64,
    pub closed_trades: u64,
    pub winning_trades: u64,
    pub holdings: BTreeMap<String, Holding>,
    pub executions: Vec<Execution>,
    pub decisions: Vec<(Decision, DecisionOutcome)>,
    pub risk_orders: Vec<RiskOrder>,
}

pub struct StagedDay<'run, 'market> {
    replay: &'run mut Replay<'market>,
    state: State,
    report: DaySettlement,
    next_date: Option<NaiveDate>,
}

impl<'market> Replay<'market> {
    pub fn next_trading_date(&self) -> Option<NaiveDate> {
        self.next_date
    }

    pub fn new(market: &'market MarketHistory, config: ReplayConfig) -> Result<Self, ReplayError> {
        if config.start_date > config.end_date
            || !percent(config.max_position_pct)
            || !percent(config.min_confidence)
            || !config.risk.valid()
        {
            return Err(ReplayError::InvalidConfig);
        }
        let first_date = market
            .first_date(config.start_date, config.end_date)
            .ok_or(ReplayError::NoTradingDates)?;
        let state = State {
            ledger: SimulationLedger::new(config.initial_capital)?,
            holdings: BTreeMap::new(),
            pending: BTreeMap::new(),
            unresolved: BTreeSet::new(),
        };
        Ok(Self {
            market,
            config,
            next_date: Some(first_date),
            day_index: 0,
            state,
        })
    }

    /// Stage the next available trading day. The fee book is selected by the
    /// caller for this day, including executions of earlier decisions.
    pub fn stage(&mut self, fees: &FeeBook) -> Result<Option<StagedDay<'_, 'market>>, ReplayError> {
        let Some(date) = self.next_date else {
            return Ok(None);
        };
        let mut state = self.state.clone();
        let is_decision_day = self.day_index % self.config.step_days == 0;
        let mut executions = Vec::new();
        if let Some(orders) = state.pending.remove(&date) {
            for order in orders {
                state.unresolved.remove(&order.symbol);
                let open = self
                    .market
                    .quote(&order.symbol, date)
                    .and_then(|bar| bar.open);
                executions.push(execute_open(
                    &mut state,
                    &self.config,
                    fees,
                    order,
                    open,
                    date,
                )?);
            }
        }
        let mut breaches = Vec::new();
        for (symbol, holding) in &mut state.holdings {
            if let Some(close) = self.market.quote(symbol, date).and_then(|bar| bar.close) {
                holding.last_mark = close;
                holding.holding_bars = holding
                    .holding_bars
                    .saturating_add(u32::from(date > holding.bought_on));
                if !state.unresolved.contains(symbol) {
                    let breach = self.config.risk.evaluate(
                        self.market,
                        symbol,
                        date,
                        holding.buy_price,
                        close,
                        holding.holding_bars,
                    );
                    if let Some(breach) = breach {
                        breaches.push((symbol.clone(), breach));
                    }
                }
            }
        }
        let report = DaySettlement::new(&state, date, is_decision_day, executions)?;
        let next_date = self.market.next_date(date, self.config.end_date);
        let mut staged = StagedDay {
            replay: self,
            state,
            report,
            next_date,
        };
        for (symbol, breach) in breaches {
            let trigger = match breach.basis {
                RiskBasis::FixedStop | RiskBasis::AdaptiveStop => Trigger::StopLoss,
                RiskBasis::TakeProfit => Trigger::TakeProfit,
            };
            let outcome = decision_outcome(staged.queue(&symbol, Intent::Sell, trigger, ""));
            staged.report.risk_orders.push(RiskOrder {
                symbol,
                breach,
                outcome,
            });
        }
        Ok(Some(staged))
    }
}

impl StagedDay<'_, '_> {
    pub fn view(&self) -> &DaySettlement {
        &self.report
    }

    pub fn decide(&mut self, decision: Decision) -> DecisionOutcome {
        let outcome = decision_outcome(self.admit(&decision));
        self.report.decisions.push((decision, outcome));
        outcome
    }

    /// Terminal valuation explicitly closes remaining positions at their last
    /// known mark. The final-day decision path still requires a subsequent open.
    pub fn liquidate(&mut self, fees: &FeeBook) -> Result<(), ReplayError> {
        if self.next_date.is_some() {
            return Err(ReplayError::BeforeLastDay);
        }
        let mut state = self.state.clone();
        let date = self.report.date;
        let mut executions = Vec::new();
        for (symbol, holding) in std::mem::take(&mut state.holdings) {
            let outcome = execute_sale(
                &mut state.ledger,
                fees,
                &symbol,
                holding,
                holding.last_mark,
                date,
            )?;
            executions.push(Execution {
                decision_date: date,
                date,
                symbol,
                side: Side::Sell,
                trigger: Trigger::FinalLiquidation,
                reason: String::new(),
                outcome,
            });
        }
        self.report.update(&state)?;
        self.report.executions.extend(executions);
        self.state = state;
        Ok(())
    }

    /// Adopt the staged state only after its settlement has been accepted.
    pub fn commit(self) -> DaySettlement {
        self.replay.state = self.state;
        self.replay.next_date = self.next_date;
        self.replay.day_index += 1;
        self.report
    }

    fn admit(&mut self, decision: &Decision) -> Result<(), Rejection> {
        if !self.report.is_decision_day {
            return Err(Rejection::BetweenDecisionDates);
        }
        let symbol = decision.symbol.as_str();
        if symbol.is_empty() || symbol.chars().any(char::is_whitespace) {
            return Err(Rejection::InvalidSymbol);
        }
        if !percent(decision.confidence) {
            return Err(Rejection::InvalidConfidence);
        }
        if decision.confidence < self.replay.config.min_confidence {
            return Err(Rejection::LowConfidence);
        }
        if self.state.unresolved.contains(symbol) {
            return Err(Rejection::PendingOrder);
        }
        let config = &self.replay.config;
        let intent = match decision.intent {
            Intent::Buy { amount } => {
                if !amount.is_finite() || amount <= 0.0 {
                    return Err(Rejection::InvalidAmount);
                }
                if self.state.holdings.contains_key(symbol) {
                    return Err(Rejection::AlreadyHeld);
                }
                let (queued_buys, projected_cash) = self.projected_buy_state();
                if self.state.holdings.len().saturating_add(queued_buys) >= config.max_positions {
                    return Err(Rejection::PositionLimit);
                }
                let amount = amount.min(self.report.equity * (config.max_position_pct / 100.0));
                let available_spendable = projected_cash * HISTORICAL_SPENDABLE_CASH;
                if amount.min(available_spendable) < HISTORICAL_MINIMUM_ORDER {
                    return Err(Rejection::InsufficientCash);
                }
                Intent::Buy { amount }
            }
            Intent::Sell if !self.state.holdings.contains_key(symbol) => {
                return Err(Rejection::NoPosition)
            }
            Intent::Sell => Intent::Sell,
        };
        self.queue(symbol, intent, Trigger::Decision, &decision.reason)
    }

    fn projected_buy_state(&self) -> (usize, f64) {
        let mut queued_buys = 0usize;
        let mut projected_cash = self.state.ledger.cash();
        for order in self.state.pending.values().flatten() {
            if let Intent::Buy { amount } = order.intent {
                queued_buys = queued_buys.saturating_add(1);
                let spendable = projected_cash * HISTORICAL_SPENDABLE_CASH;
                let gross = amount.min(spendable);
                if gross >= HISTORICAL_MINIMUM_ORDER {
                    projected_cash = (projected_cash - gross).max(0.0);
                }
            }
        }
        (queued_buys, projected_cash)
    }

    fn queue(
        &mut self,
        symbol: &str,
        intent: Intent,
        trigger: Trigger,
        reason: &str,
    ) -> Result<(), Rejection> {
        let date = self
            .replay
            .market
            .next_bar_date(symbol, self.report.date, self.replay.config.end_date)
            .ok_or(Rejection::NoNextBar)?;
        self.state
            .pending
            .entry(date)
            .or_default()
            .push(PendingOrder {
                decided_on: self.report.date,
                symbol: symbol.to_owned(),
                intent,
                trigger,
                reason: reason.to_owned(),
            });
        self.state.unresolved.insert(symbol.to_owned());
        Ok(())
    }
}

impl DaySettlement {
    fn new(
        state: &State,
        date: NaiveDate,
        is_decision_day: bool,
        executions: Vec<Execution>,
    ) -> Result<Self, SimulationError> {
        let mut report = Self {
            date,
            is_decision_day,
            executions,
            decisions: Vec::new(),
            risk_orders: Vec::new(),
            cash: 0.0,
            equity: 0.0,
            total_fees: 0.0,
            closed_trades: 0,
            winning_trades: 0,
            holdings: BTreeMap::new(),
        };
        report.update(state)?;
        Ok(report)
    }

    fn update(&mut self, state: &State) -> Result<(), SimulationError> {
        let positions: Vec<_> = state
            .holdings
            .values()
            .copied()
            .map(Holding::position)
            .collect();
        self.equity = state.ledger.value(&positions)?;
        self.cash = state.ledger.cash();
        self.total_fees = state.ledger.total_fees();
        self.closed_trades = state.ledger.closed_trades();
        self.winning_trades = state.ledger.winning_trades();
        self.holdings.clone_from(&state.holdings);
        Ok(())
    }
}

fn execute_open(
    state: &mut State,
    config: &ReplayConfig,
    fees: &FeeBook,
    order: PendingOrder,
    open: Option<f64>,
    date: NaiveDate,
) -> Result<Execution, SimulationError> {
    let side = match order.intent {
        Intent::Buy { .. } => Side::Buy,
        Intent::Sell => Side::Sell,
    };
    let reject = |reason| ExecutionOutcome::Rejected { reason };
    let outcome = match (order.intent, open) {
        (_, None) => reject(Rejection::NoOpeningPrice),
        (Intent::Buy { .. }, _) if state.holdings.contains_key(&order.symbol) => {
            reject(Rejection::AlreadyHeld)
        }
        (Intent::Buy { .. }, _) if state.holdings.len() >= config.max_positions => {
            reject(Rejection::PositionLimit)
        }
        (Intent::Buy { amount }, Some(price)) => {
            if !amount.is_finite() || amount < HISTORICAL_MINIMUM_ORDER {
                reject(Rejection::InvalidAmount)
            } else {
                let gross = amount.min(spendable_cash(&state.ledger));
                if gross < HISTORICAL_MINIMUM_ORDER {
                    reject(Rejection::InsufficientCash)
                } else {
                    let (shares, fee) =
                        state.ledger.settle_buy(fees, &order.symbol, gross, price)?;
                    state.holdings.insert(
                        order.symbol.clone(),
                        Holding {
                            shares,
                            buy_price: price,
                            bought_on: date,
                            last_mark: price,
                            holding_bars: 0,
                        },
                    );
                    ExecutionOutcome::Filled {
                        price,
                        shares,
                        fee,
                        realized_pnl_pct: None,
                    }
                }
            }
        }
        (Intent::Sell, Some(price)) => {
            if let Some(holding) = state.holdings.remove(&order.symbol) {
                execute_sale(&mut state.ledger, fees, &order.symbol, holding, price, date)?
            } else {
                reject(Rejection::NoPosition)
            }
        }
    };
    Ok(Execution {
        decision_date: order.decided_on,
        date,
        symbol: order.symbol,
        side,
        trigger: order.trigger,
        reason: order.reason,
        outcome,
    })
}

fn execute_sale(
    ledger: &mut SimulationLedger,
    fees: &FeeBook,
    symbol: &str,
    holding: Holding,
    price: f64,
    date: NaiveDate,
) -> Result<ExecutionOutcome, SimulationError> {
    let holding_days = u32::try_from((date - holding.bought_on).num_days())
        .map_err(|_| SimulationError::InvalidAmount)?;
    let (pnl, fee) = ledger.settle_exit(fees, symbol, holding.position(), price, holding_days)?;
    Ok(ExecutionOutcome::Filled {
        price,
        shares: holding.shares,
        fee,
        realized_pnl_pct: Some(pnl),
    })
}

fn spendable_cash(ledger: &SimulationLedger) -> f64 {
    ledger.cash() * HISTORICAL_SPENDABLE_CASH
}

fn decision_outcome(result: Result<(), Rejection>) -> DecisionOutcome {
    match result {
        Ok(()) => DecisionOutcome::Queued,
        Err(reason) => DecisionOutcome::Rejected { reason },
    }
}

fn percent(value: f64) -> bool {
    (0.0..=100.0).contains(&value)
}
