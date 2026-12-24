//! The marker witness a resident presents before applying scheduled compaction.
//! Authorities verify the current owner, marker and worker lease in one transaction.

use serde_json::{json, Map, Value};

pub const NAMESPACE: &str = "conversation.working_view_compaction.v1";
pub const CLAIM: &str = "scheduled_compaction_claim";

pub struct LiveClaim<'a> {
    pub owner: u64,
    pub conversation: &'a str,
    pub turn: &'a str,
    pub attempt: &'a str,
    pub worker: &'a str,
    pub token: u64,
}

impl<'a> LiveClaim<'a> {
    pub fn from_marker(marker: &'a Value) -> Result<Option<Self>, &'static str> {
        let Some(proof) = marker.get("claim") else {
            return Ok(None);
        };
        let invalid = "Invalid recorded scheduled compaction claim";
        let text = |value: &'a Value, maximum| {
            value
                .as_str()
                .filter(|text| !text.is_empty() && text.chars().count() <= maximum)
                .ok_or(invalid)
        };
        if proof.as_object().is_none_or(|fields| fields.len() != 4) {
            return Err(invalid);
        }
        Ok(Some(Self {
            owner: marker["owner"]
                .as_u64()
                .filter(|owner| *owner > 0)
                .ok_or(invalid)?,
            conversation: text(&marker["conversationId"], 256)?,
            turn: text(&proof["turnId"], 128)?,
            attempt: text(&proof["attemptId"], 128)?,
            worker: text(&proof["workerId"], 256)?,
            token: proof["fencingToken"]
                .as_u64()
                .filter(|token| *token > 0 && *token <= i64::MAX as u64)
                .ok_or(invalid)?,
        }))
    }
}

pub struct MarkerClaim<'a> {
    pub conversation: &'a str,
    pub turn: &'a str,
    pub attempt: &'a str,
    pub worker_claim: &'a Value,
    pub owner: u64,
    pub version: u64,
    pub expected: &'a Value,
}

impl<'a> MarkerClaim<'a> {
    pub fn parse(payload: &'a Map<String, Value>) -> Option<Self> {
        let request = payload.get(CLAIM)?;
        let text = |value: &'a Value, maximum| {
            value
                .as_str()
                .filter(|text| !text.is_empty() && text.chars().count() <= maximum)
        };
        let owner = payload
            .get("user_id")?
            .as_u64()
            .filter(|owner| *owner > 0)?;
        let version = payload
            .get("expected_version")?
            .as_u64()
            .filter(|version| *version > 0 && *version < i64::MAX as u64)?;
        let conversation = text(payload.get("conversation_id")?, 256)?;
        let turn = text(&request["turn_id"], 128)?;
        let attempt = text(&request["attempt_id"], 128)?;
        let expected = payload.get("expected_value")?;
        let id = text(&expected["requestId"], 128)?;
        let worker_claim = &request["worker_claim"];
        text(&worker_claim["worker_id"], 256)?;
        worker_claim["fencing_token"]
            .as_i64()
            .filter(|token| *token > 0)?;
        if payload.get("namespace").and_then(Value::as_str) != Some(NAMESPACE)
            || payload.contains_key("value")
            || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
            || expected["owner"] != owner
            || expected["conversationId"] != conversation
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || LiveClaim::from_marker(expected).is_err()
            || request.as_object()?.len() != 3
            || worker_claim.as_object()?.len() != 2
        {
            return None;
        }
        Some(Self {
            conversation,
            turn,
            attempt,
            worker_claim,
            owner,
            version,
            expected,
        })
    }

    pub fn claimed_value(&self) -> Value {
        let mut claimed = self.expected.clone();
        claimed["claim"] = json!({
            "turnId": self.turn, "attemptId": self.attempt,
            "workerId": self.worker_claim["worker_id"], "fencingToken": self.worker_claim["fencing_token"],
        });
        claimed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unclaimed_marker() -> Value {
        json!({
            "owner": 5,
            "conversationId": "conv-5",
            "requestId": "req_01-ok"
        })
    }

    fn sample_payload() -> Map<String, Value> {
        json!({
            "namespace": NAMESPACE,
            "user_id": 5,
            "tenant_id": "",
            "conversation_id": "conv-5",
            "expected_version": 3,
            "expected_value": unclaimed_marker(),
            CLAIM: {
                "turn_id": "turn-1",
                "attempt_id": "att-1",
                "worker_claim": {
                    "worker_id": "worker-a",
                    "fencing_token": 7
                }
            }
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn marker_claim_parse_produces_claimed_value_round_tripping_through_live_claim() {
        assert!(LiveClaim::from_marker(&unclaimed_marker())
            .unwrap()
            .is_none());

        let payload = sample_payload();
        let claim = MarkerClaim::parse(&payload).unwrap();
        assert_eq!(claim.owner, 5);
        assert_eq!(claim.version, 3);
        assert_eq!(claim.conversation, "conv-5");
        assert_eq!(claim.turn, "turn-1");
        assert_eq!(claim.attempt, "att-1");

        let claimed = claim.claimed_value();
        let live = LiveClaim::from_marker(&claimed).unwrap().unwrap();
        assert_eq!(live.owner, 5);
        assert_eq!(live.conversation, "conv-5");
        assert_eq!(live.turn, "turn-1");
        assert_eq!(live.attempt, "att-1");
        assert_eq!(live.worker, "worker-a");
        assert_eq!(live.token, 7);
    }

    #[test]
    fn live_claim_and_marker_claim_reject_malformed_scopes_fences_and_extra_fields() {
        let mut bad_claim_fields = unclaimed_marker();
        bad_claim_fields["claim"] = json!({
            "turnId": "t",
            "attemptId": "a",
            "workerId": "w",
            "fencingToken": 1,
            "extra": true
        });
        assert_eq!(
            LiveClaim::from_marker(&bad_claim_fields).err(),
            Some("Invalid recorded scheduled compaction claim")
        );

        let mut zero_token = unclaimed_marker();
        zero_token["claim"] = json!({
            "turnId": "t",
            "attemptId": "a",
            "workerId": "w",
            "fencingToken": 0
        });
        assert_eq!(
            LiveClaim::from_marker(&zero_token).err(),
            Some("Invalid recorded scheduled compaction claim")
        );

        let base = sample_payload();

        let mut with_value = base.clone();
        with_value.insert("value".into(), json!({}));
        assert!(MarkerClaim::parse(&with_value).is_none());

        let mut bad_request_id = base.clone();
        bad_request_id["expected_value"]["requestId"] = json!("bad/id");
        assert!(MarkerClaim::parse(&bad_request_id).is_none());

        let mut wrong_owner = base.clone();
        wrong_owner["expected_value"]["owner"] = json!(6);
        assert!(MarkerClaim::parse(&wrong_owner).is_none());

        let mut bad_existing_claim = base.clone();
        bad_existing_claim["expected_value"] = bad_claim_fields;
        assert!(MarkerClaim::parse(&bad_existing_claim).is_none());

        let mut extra_worker_field = base.clone();
        extra_worker_field[CLAIM]["worker_claim"]["extra"] = json!(1);
        assert!(MarkerClaim::parse(&extra_worker_field).is_none());

        let mut non_empty_tenant = base.clone();
        non_empty_tenant.insert("tenant_id".into(), json!("tenant-1"));
        assert!(MarkerClaim::parse(&non_empty_tenant).is_none());

        let mut zero_version = base;
        zero_version.insert("expected_version".into(), json!(0));
        assert!(MarkerClaim::parse(&zero_version).is_none());
    }
}
