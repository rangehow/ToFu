//! The owned browser subscription that authorizes a paper build to publish.

use serde_json::Value;

pub const TASK_NAMESPACE: &str = "paper.build.task.v1";
pub const TASK_ID_FIELD: &str = "viewer_task_id";
pub const CANCELLED_CODE: &str = "paper_build_cancelled";

pub fn valid_task_id(task_id: &str) -> bool {
    task_id
        .strip_prefix("pb-")
        .and_then(|suffix| suffix.split_once('-'))
        .is_some_and(|(time, sequence)| {
            time.parse::<u64>()
                .is_ok_and(|number| number.to_string() == time)
                && sequence
                    .parse::<u64>()
                    .is_ok_and(|number| number > 0 && number.to_string() == sequence)
        })
}

pub fn task_key(owner: u64, task_id: &str) -> String {
    format!("{owner}:{task_id}")
}

pub fn is_attached(row: &Value, owner: u64, task_id: &str, now_ms: u64) -> bool {
    row["owner_user_id"].as_u64() == Some(owner)
        && row["task_id"] == task_id
        && row["detached"].as_bool() == Some(false)
        && matches!(row["status"].as_str(), Some("queued" | "running"))
        && row["expires_at_ms"]
            .as_u64()
            .is_some_and(|expiry| expiry > now_ms)
}

pub fn revoked_result() -> Value {
    serde_json::json!({"current":false,"published":false,"viewer_cancelled":true})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paper_viewer_requires_the_exact_live_owner_and_task() {
        assert!(valid_task_id("pb-123-1"));
        assert!(!valid_task_id("pb-123-01"));
        assert!(!valid_task_id("abc-123-1"));
        let mut row = serde_json::json!({
            "owner_user_id":8,"task_id":"pb-123-1","detached":false,"status":"running","expires_at_ms":42,
        });
        assert!(is_attached(&row, 8, "pb-123-1", 41));
        assert!(!is_attached(&row, 9, "pb-123-1", 41));
        assert!(!is_attached(&row, 8, "pb-123-2", 41));
        assert!(!is_attached(&row, 8, "pb-123-1", 42));
        row["detached"] = serde_json::json!(true);
        assert!(!is_attached(&row, 8, "pb-123-1", 41));
    }
}
