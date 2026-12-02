//! Top-level JSON-lines RPC dispatcher routing across all 5 studio domains.

use crate::daily_report::{self, DailyReportState};
use crate::error::{StudioError, StudioResult};
use crate::knowledge::{self, KnowledgeState};
use crate::optimizer::{self, OptimizerState};
use crate::skills::{self, SkillsState};
use crate::translate::{self, TranslateState};
use serde_json::{json, Value};

#[derive(Default)]
pub struct RpcState {
    pub translate: TranslateState,
    pub skills: SkillsState,
    pub knowledge: KnowledgeState,
    pub daily_report: DailyReportState,
    pub optimizer: OptimizerState,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn all_ops() -> Vec<&'static str> {
    let mut ops = vec!["version", "ping", "ops"];
    ops.extend_from_slice(translate::OPS);
    ops.extend_from_slice(skills::OPS);
    ops.extend_from_slice(knowledge::OPS);
    ops.extend_from_slice(daily_report::OPS);
    ops.extend_from_slice(optimizer::OPS);
    ops
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> StudioResult<Value> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-knowledge-studio",
            "version": crate::VERSION,
            "protocol": crate::PROTOCOL_VERSION,
        })),
        "ping" => Ok(json!({
            "ok": true,
            "crate": "tofu-knowledge-studio",
            "protocol": crate::PROTOCOL_VERSION,
        })),
        "ops" => Ok(json!(all_ops())),
        _ if op.starts_with("translate_") => translate::dispatch(&mut state.translate, op, payload),
        _ if op.starts_with("skills_") => skills::dispatch(&mut state.skills, op, payload),
        _ if op.starts_with("knowledge_") => knowledge::dispatch(&mut state.knowledge, op, payload),
        _ if op.starts_with("daily_report_") => {
            daily_report::dispatch(&mut state.daily_report, op, payload)
        }
        _ if op.starts_with("optimizer_") => optimizer::dispatch(&mut state.optimizer, op, payload),
        _ => Err(StudioError::value_error(format!(
            "unknown tofu-knowledge-studio op: {op}"
        ))),
    }
}
