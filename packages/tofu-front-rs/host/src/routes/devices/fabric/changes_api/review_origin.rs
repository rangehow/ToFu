//! Idempotent entry to a resource review from a conversation tool round.
//! The key locates review records. It conveys neither grants nor approval.

use super::{read_change, ChangeRecord, NativeRoutes, RouteStorageError, Settlement};
use crate::routes::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tofu_contracts::legacy_json::canonical_json_str;
use tofu_resource_fabric::changes::valid_change_id;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    conversation_id: String,
    turn_id: String,
    round: u64,
}

pub(super) struct ReviewOrigin {
    first: String,
    replace_review: Option<String>,
}

pub(super) enum ReviewSlot {
    Existing(Box<ChangeRecord>),
    Create(String),
}

impl ReviewOrigin {
    pub(super) fn take(
        owner: u64,
        tenant: &str,
        input: &mut Map<String, Value>,
    ) -> Result<Option<Self>, String> {
        let replacement = input
            .remove("replace_review")
            .map(|value| {
                value
                    .as_str()
                    .filter(|id| valid_change_id(id))
                    .map(str::to_owned)
                    .ok_or("Use the ID of the outdated resource review.")
            })
            .transpose()?;
        let Some(origin) = input.remove("review_origin") else {
            if replacement.is_some() {
                return Err(
                    "Supply the original tool round when reviewing updated resources.".into(),
                );
            }
            return Ok(None);
        };
        let origin: Origin = serde_json::from_value(origin)
            .map_err(|_| "Use a conversation and tool round for the resource review.")?;
        if [&origin.conversation_id, &origin.turn_id]
            .into_iter()
            .any(|id| id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err("Use a conversation and tool round for the resource review.".into());
        }
        let first = derived_id(&json!([
            "command-resource-review-v1",
            owner,
            tenant,
            origin,
            input
        ]));
        Ok(Some(Self {
            first,
            replace_review: replacement,
        }))
    }

    pub(super) async fn open(
        &self,
        routes: &NativeRoutes,
        owner: u64,
    ) -> Result<Result<ReviewSlot, String>, RouteStorageError> {
        let mut id = self.first.clone();
        let mut previous: Option<ChangeRecord> = None;
        let mut replacement_seen = self.replace_review.is_none();
        loop {
            let Some((record, _)) = read_change(routes, owner, &id).await? else {
                if !replacement_seen {
                    return Ok(Err(
                        "The outdated review does not belong to this tool result.".into(),
                    ));
                }
                return Ok(Ok(match previous {
                    Some(stale) if self.replace_review.as_deref() != Some(stale.id.as_str()) => {
                        ReviewSlot::Existing(Box::new(stale))
                    }
                    _ => ReviewSlot::Create(id),
                }));
            };
            replacement_seen |= self.replace_review.as_deref() == Some(record.id.as_str());
            if !matches!(record.settlement, Settlement::RevisionChanged { .. }) {
                return if replacement_seen {
                    Ok(Ok(ReviewSlot::Existing(Box::new(record))))
                } else {
                    Ok(Err(
                        "The outdated review does not belong to this tool result.".into(),
                    ))
                };
            }
            // Only an explicitly refreshed, known-stale review can create a
            // successor. A new ID keeps old confirmation requests tied to
            // the exact preview they displayed.
            id = derived_id(&json!(["command-resource-review-successor-v1", record.id]));
            previous = Some(record);
        }
    }
}

fn derived_id(value: &Value) -> String {
    let digest = sha256_hex(canonical_json_str(value).as_bytes());
    format!("rch-{}", &digest[..32])
}
