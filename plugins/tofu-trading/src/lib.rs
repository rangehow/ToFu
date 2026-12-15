//! Historical replay, accounting and reporting for the optional trading plugin.

pub mod fees;
pub mod ledger;
pub mod market;
pub mod metrics;
pub mod reconcile;
pub mod replay;
pub mod risk;
pub mod scenario;
pub mod session;
pub mod storage;

use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimulationError {
    InvalidAmount,
    InvalidPrice,
    InvalidSchedule,
    InsufficientCash,
    InvalidEquityHistory,
}

impl fmt::Display for SimulationError {
    fn fmt(&self, format: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidAmount => "Simulation amount must be finite and positive",
            Self::InvalidPrice => "Simulation price and quantity must be finite and positive",
            Self::InvalidSchedule => "Simulation fee schedule has an invalid rate or floor",
            Self::InsufficientCash => "Simulation has insufficient cash for the admitted fill",
            Self::InvalidEquityHistory => "Simulation equity history is incomplete or nonfinite",
        };
        format.write_str(message)
    }
}

impl std::error::Error for SimulationError {}
