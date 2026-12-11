//! Preserve committed steer records across ordinary Worker projection replacement.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

const COMMITTED_STEER_RECORDS: &str = "_userSteerInjects";
pub const BLOCK_PREFIX: &str = "injection:user-steer:";
/// Older executors only consume `BLOCK_PREFIX` and must skip unhydrated reports.
pub const REPORT_BLOCK_PREFIX: &str = "injection:router-report:";
/// Stored steer records carry at most this much preview text.
pub const PREVIEW_CHARS: usize = 1200;

/// Canonical ascending durable-queue priorities (`ORDER BY priority, position, id`;
/// smaller numeric value executes first). Human owner input always preempts
/// synthetic coordinator wakes, peer relays, and background continuations.
pub const QUEUE_PRIORITY_HUMAN_STEER_FALLBACK: u64 = 10;
pub const QUEUE_PRIORITY_HUMAN: u64 = 20;
pub const QUEUE_PRIORITY_PEER_OR_WAKE: u64 = 60;
pub const QUEUE_PRIORITY_BACKGROUND_RECEIPT: u64 = 80;
pub const QUEUE_PRIORITY_CONTINUATION: u64 = 100;

/// Private receipt added to the Worker event that closes an accepted provider round.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub round: u32,
    pub blocks: BTreeSet<String>,
}

impl Delivery {
    pub fn from_event(value: Option<&Value>, event: &Value) -> Result<Option<Self>, &'static str> {
        let Some(value) = value else { return Ok(None) };
        let invalid = "Steer delivery requires an accepted provider round";
        let delivery: Self = serde_json::from_value(value.clone()).map_err(|_| invalid)?;
        if delivery.round == 0
            || delivery.blocks.is_empty()
            || !delivery.blocks.iter().all(|block| {
                block
                    .strip_prefix(BLOCK_PREFIX)
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                    || is_report_block(block)
            })
            || event["type"] != "round_end"
            || event["roundNum"] != delivery.round
            || !matches!(
                event["reason"].as_str(),
                Some("complete" | "tool_calls" | "intent_stall")
            )
        {
            return Err(invalid);
        }
        Ok(Some(delivery))
    }
}

pub fn committed_record(record: &Value) -> Option<&str> {
    let block = record.get("blockId")?.as_str()?;
    (block.starts_with(BLOCK_PREFIX) || is_report_block(block)).then_some(block)
}

fn is_report_block(block: &str) -> bool {
    block
        .strip_prefix(REPORT_BLOCK_PREFIX)
        .is_some_and(crate::router_report_notice::is_relay_task_id)
}

pub fn confirm_records(
    previous: &Map<String, Value>,
    candidate: &mut Map<String, Value>,
    delivery: &Delivery,
) -> Result<(), &'static str> {
    let invalid = "Steer delivery does not match the Turn's committed pending blocks";
    let mut records = previous
        .get(COMMITTED_STEER_RECORDS)
        .and_then(Value::as_array)
        .ok_or(invalid)?
        .clone();
    let mut remaining: BTreeSet<&str> = delivery.blocks.iter().map(String::as_str).collect();
    for record in &mut records {
        let Some(block) = committed_record(record).filter(|block| delivery.blocks.contains(*block))
        else {
            continue;
        };
        if !remaining.remove(block) {
            return Err(invalid);
        }
        match record["deliveryState"].as_str() {
            Some("pending") => {
                record["deliveryState"] = json!("delivered");
                record["round"] = json!(delivery.round);
            }
            Some("delivered") if record["round"] == delivery.round => {}
            _ => return Err(invalid),
        }
    }
    if !remaining.is_empty() {
        return Err(invalid);
    }
    candidate.insert(COMMITTED_STEER_RECORDS.into(), Value::Array(records));
    Ok(())
}

pub fn has_committed_records(projection: &Map<String, Value>) -> bool {
    projection
        .get(COMMITTED_STEER_RECORDS)
        .and_then(Value::as_array)
        .is_some_and(|records| !records.is_empty())
}

pub fn preserve_omitted_records(
    previous: &Map<String, Value>,
    candidate: &mut Map<String, Value>,
) -> bool {
    if candidate.contains_key(COMMITTED_STEER_RECORDS) || !has_committed_records(previous) {
        return false;
    }
    candidate.insert(
        COMMITTED_STEER_RECORDS.into(),
        previous[COMMITTED_STEER_RECORDS].clone(),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_confirms_only_its_owned_pending_blocks_and_is_idempotent() {
        let acknowledged = format!("{BLOCK_PREFIX}first");
        let unrelated = format!("{BLOCK_PREFIX}second");
        let original = json!({"_userSteerInjects":[
            {"blockId":acknowledged,"deliveryState":"pending","author":{"actor":"human","text":"Original"}},
            {"blockId":unrelated,"deliveryState":"queued","previews":[{"text":"Second"}]},
        ]});
        let previous = original.as_object().unwrap();
        let event = json!({"type":"round_end","roundNum":2,"reason":"complete"});
        let both = json!({"round":2,"blocks":[acknowledged,unrelated]});
        let mut candidate = Map::new();
        assert!(confirm_records(
            previous,
            &mut candidate,
            &Delivery::from_event(Some(&both), &event).unwrap().unwrap()
        )
        .is_err());
        assert!(candidate.is_empty());

        let exact = json!({"round":2,"blocks":[acknowledged]});
        assert!(Delivery::from_event(
            Some(&exact),
            &json!({"type":"round_end","roundNum":2,"reason":"error"})
        )
        .is_err());
        let exact = Delivery::from_event(Some(&exact), &event).unwrap().unwrap();
        confirm_records(previous, &mut candidate, &exact).unwrap();
        let records = &candidate[COMMITTED_STEER_RECORDS];
        assert_eq!(records[0]["deliveryState"], "delivered");
        assert_eq!(records[0]["round"], 2);
        assert_eq!(
            records[0]["author"],
            original[COMMITTED_STEER_RECORDS][0]["author"]
        );
        assert_eq!(records[1], original[COMMITTED_STEER_RECORDS][1]);
        let mut replay = Map::new();
        confirm_records(&candidate, &mut replay, &exact).unwrap();
        assert_eq!(candidate, replay);
    }

    #[test]
    fn long_report_blocks_are_distinct_from_the_legacy_user_steer_lane() {
        let block = format!("{REPORT_BLOCK_PREFIX}router-relay:{}", "a".repeat(64));
        assert!(!block.starts_with(BLOCK_PREFIX));
        let previous = json!({"_userSteerInjects":[{"blockId":block,"deliveryState":"pending"}]});
        let receipt = json!({"round":1,"blocks":[block]});
        let event = json!({"type":"round_end","roundNum":1,"reason":"complete"});
        let delivery = Delivery::from_event(Some(&receipt), &event)
            .unwrap()
            .unwrap();
        let mut candidate = Map::new();
        confirm_records(previous.as_object().unwrap(), &mut candidate, &delivery).unwrap();
        assert_eq!(
            candidate[COMMITTED_STEER_RECORDS][0]["deliveryState"],
            "delivered"
        );
        let malformed =
            json!({"round":1,"blocks":[format!("{REPORT_BLOCK_PREFIX}router-relay:fake")]});
        assert!(Delivery::from_event(Some(&malformed), &event).is_err());
    }
}
