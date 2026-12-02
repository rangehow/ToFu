//! Execution lane job identity and admission failure specs
//! (`lib/translate/execution.py`).

use crate::error::{StudioError, StudioResult};
use crate::util::{opt_str, req_str};
use serde_json::{json, Value};

pub fn format_lane_job_id(mode: &str, prefix: &str, job_id: &str) -> StudioResult<String> {
    match mode {
        "runtime" => Ok(format!("{prefix}:{job_id}")),
        "attended" => {
            if job_id.is_empty() {
                return Err(StudioError::value_error("job_id must be non-empty"));
            }
            Ok(format!("attended:{job_id}"))
        }
        "reconstructible" => {
            if job_id.is_empty() {
                return Err(StudioError::value_error("job_id must be non-empty"));
            }
            Ok(format!("reconstructible:{job_id}"))
        }
        _ => Err(StudioError::value_error(format!(
            "unknown execution job id mode: {mode}"
        ))),
    }
}

pub fn op_execution_job_id(payload: &Value) -> StudioResult<Value> {
    let mode = req_str(payload, "mode")?;
    let prefix = opt_str(payload, "prefix").unwrap_or("");
    let job_id = opt_str(payload, "job_id").unwrap_or("");
    Ok(json!(format_lane_job_id(mode, prefix, job_id)?))
}

pub fn op_execution_start_failed_spec(_payload: &Value) -> StudioResult<Value> {
    Ok(json!({
        "kind": "task_start_failed",
        "detail": "Translation worker could not start; retry shortly",
        "context": "translation:worker_start_failed",
        "source": "lib.translate.execution",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lane_job_ids() {
        assert_eq!(
            format_lane_job_id("runtime", "translate", "abc").unwrap(),
            "translate:abc"
        );
        assert_eq!(
            format_lane_job_id("attended", "", "job1").unwrap(),
            "attended:job1"
        );
        assert_eq!(
            format_lane_job_id("reconstructible", "", "seg:1").unwrap(),
            "reconstructible:seg:1"
        );
        assert!(format_lane_job_id("attended", "", "").is_err());
        assert!(format_lane_job_id("reconstructible", "", "").is_err());
    }
}
