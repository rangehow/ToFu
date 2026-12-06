//! Private storage projection for scanning retained simulation metadata.

use serde_json::{Map, Value};

pub const INDEX_ONLY: &str = "trading_sim_index_v1";

#[derive(Clone, Copy)]
pub enum Archive {
    Sessions,
    Journal,
    Strategies,
    Performance,
}

impl Archive {
    pub const fn table(self) -> &'static str {
        match self {
            Self::Sessions => "trading_sim_sessions",
            Self::Journal => "trading_sim_journal",
            Self::Strategies => "trading_strategies",
            Self::Performance => "trading_strategy_performance",
        }
    }

    pub fn requested(
        namespace: &str,
        action: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<Self>, &'static str> {
        const INVALID: &str = "Invalid trading simulation index projection";
        match payload.get(INDEX_ONLY) {
            None => Ok(None),
            Some(Value::Bool(true)) if namespace == "tofu.trading" && action == "list" => {
                let filters = payload.get("filters").ok_or(INVALID)?;
                if !filters["owner_user_id"]
                    .as_u64()
                    .is_some_and(|owner| owner > 0)
                {
                    return Err(INVALID);
                }
                let archive = match filters["logical_table"].as_str() {
                    Some(table) if table == Self::Sessions.table() => Self::Sessions,
                    Some(table) if table == Self::Journal.table() => Self::Journal,
                    Some(table) if table == Self::Strategies.table() => Self::Strategies,
                    Some(table) if table == Self::Performance.table() => Self::Performance,
                    _ => return Err(INVALID),
                };
                Ok(Some(archive))
            }
            Some(_) => Err(INVALID),
        }
    }

    /// Keep ownership and cursor evidence while omitting archived report and
    /// reasoning bodies. Full row reads still use the original storage API.
    pub fn project(self, document: &mut Map<String, Value>) -> Result<(), &'static str> {
        const INVALID: &str = "Invalid retained trading simulation row";
        let row = document
            .get_mut("row")
            .and_then(Value::as_object_mut)
            .ok_or(INVALID)?;
        row.retain(|field, _| {
            matches!(field.as_str(), "user_id" | "id")
                || match self {
                    Self::Sessions => matches!(field.as_str(), "session_id" | "created_at"),
                    Self::Journal => {
                        matches!(field.as_str(), "session_id" | "sim_date" | "entry_type")
                    }
                    Self::Strategies => matches!(
                        field.as_str(),
                        "name" | "type" | "logic" | "scenario" | "status" | "source" | "created_at"
                    ),
                    Self::Performance => matches!(
                        field.as_str(),
                        "strategy_id" | "return_pct" | "source" | "created_at"
                    ),
                }
        });
        Ok(())
    }
}
