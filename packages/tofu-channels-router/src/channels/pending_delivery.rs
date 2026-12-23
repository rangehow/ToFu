//! Build an owner-bound delivery plan from durable channel events.
//!
//! This is the read side of C4. The future Turn admission owner must recheck
//! the captured versions and explicitly authorize nonhuman execution.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};

use super::github_sender::{protocol_error, GitHubAccount, NAMESPACE, STORAGE_LIST_PAGE_SIZE};
use super::{delivery, model, policy, runtime};

const COORDINATION_BINDING: &str = "project.coordination.binding.v1";

/// Proof added by the authorized GitHub poller at the original event claim.
/// Credential rotations for the same GitHub account preserve the binding.
pub(super) fn github_source(client: &StorageV2Client, account: &GitHubAccount) -> Value {
    json!({
        "ownerUserId":client.owner_id(), "tenantId":client.tenant_id(),
        "channel":"github", "accountUid":account.uid, "apiBaseUrl":account.base.as_str(),
    })
}

/// Read the current Global Router binding from its canonical home, then build
/// the existing routing units and nonhuman envelopes. The caller supplies the
/// canonical server-owned home, never a project or conversation from a request.
pub fn plan(client: &StorageV2Client, router_home: &str) -> StorageResult<Value> {
    let owner = client.owner_id();
    let binding_key = format!("{owner}:{:x}", Sha256::digest(router_home));
    let binding = record(client, COORDINATION_BINDING, &binding_key)?;
    let value = &binding["value"];
    let Some(router) = value["conversationId"].as_str().filter(|id| !id.is_empty()) else {
        return Ok(json!({"state":"router_unavailable","plans":[]}));
    };
    if value["user_id"].as_u64() != Some(owner)
        || value["projectPath"] != router_home
        || !binding["version"].is_u64()
    {
        return Err(protocol_error("Global Router binding ownership mismatch"));
    }
    let Some(router_conversation) = conversation(client, router)? else {
        return Ok(json!({"state":"router_unavailable","plans":[]}));
    };
    if router_conversation["metadata"]["settings"]["projectPath"]
        .as_str()
        .map(|path| path.trim_end_matches(['/', '\\']))
        != Some(router_home)
    {
        return Ok(json!({"state":"router_unavailable","plans":[]}));
    }

    let account_key = format!("u{owner}/account/github");
    let account = record(client, NAMESPACE, &account_key)?;
    let Some(github) = GitHubAccount::from_record(&account["value"]) else {
        return Ok(json!({"state":"no_enabled_source","plans":[]}));
    };
    let source = github_source(client, &github);
    let mut threads = Map::new();
    let mut verified_destinations = HashMap::new();
    verified_destinations.insert(router.to_owned(), Some(router_conversation));
    let mut claimed = Vec::new();
    let mut delivered = Map::new();

    let prefix = format!("u{owner}/event/github:");
    let mut after = String::new();
    loop {
        let mut args = json!({"namespace":NAMESPACE,"prefix":prefix,
            "limit":STORAGE_LIST_PAGE_SIZE,"include_value":true});
        if !after.is_empty() {
            args["after_key"] = json!(after);
        }
        let page = client.query("record.list", args.as_object(), None, None)?;
        let rows = page
            .as_array()
            .ok_or_else(|| protocol_error("Invalid pending channel event page"))?;
        for row in rows {
            let stored = &row["value"];
            if stored["state"] != "pending" || stored["ingressSource"] != source {
                continue;
            }
            let Some(event_id) = stored["eventId"].as_str() else {
                continue;
            };
            let Ok((thread, external)) = model::parse_event_id(event_id) else {
                continue;
            };
            let key = thread.as_str_repr();
            let Ok(order) = model::order_key(&external) else {
                continue;
            };
            if thread.channel != "github"
                || stored["thread"] != key
                || stored["externalId"] != external
                || row["key"] != format!("u{owner}/event/{key}/{order}")
                || !row["version"].is_u64()
            {
                continue;
            }
            let mut thread_row = match threads.get(&key) {
                Some(value) => value.clone(),
                None => record(client, NAMESPACE, &format!("u{owner}/thread/{key}"))?,
            };
            if thread_row["value"]["key"] != key || !thread_row["version"].is_u64() {
                continue;
            }
            let thread_value = &mut thread_row["value"];
            let mode = policy::effective_mode(&thread, Some(thread_value), Some(&account["value"]));
            if !matches!(mode.as_str(), "watch" | "mentions") {
                continue;
            }
            let original = stored["disposition"].as_str().unwrap_or_default();
            if !matches!(original, "candidate" | "context") {
                continue;
            }
            thread_value["_effectiveMode"] = json!(mode);
            thread_value["_effectiveReplyPolicy"] = json!(policy::effective_reply_policy_for(
                &thread,
                Some(thread_value),
                Some(&account["value"]),
            ));
            let mut subscribers = Vec::new();
            for id in thread_value["subscribers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !verified_destinations.contains_key(id) {
                    verified_destinations.insert(id.to_owned(), conversation(client, id)?);
                }
                if verified_destinations[id].is_some() {
                    subscribers.push(json!(id));
                }
            }
            thread_value["subscribers"] = Value::Array(subscribers);
            threads.insert(key.clone(), thread_row);
            let mentions = stored["mentionedIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let current = policy::classify_event(
                "github",
                false,
                stored["senderId"].as_str().unwrap_or_default(),
                stored["senderKind"].as_str().unwrap_or_default(),
                &mentions,
                stored["mentionsAll"] == true,
                stored["replyToSenderId"].as_str().unwrap_or_default(),
                &mode,
                &github.uid,
                false,
            )
            .map_err(|_| protocol_error("Invalid pending channel event policy"))?;
            if !matches!(current.as_str(), "candidate" | "context") {
                continue;
            }
            let disposition = if original == "context" {
                "context"
            } else {
                &current
            };
            let Some(receipts) = stored["deliveries"].as_array() else {
                return Err(protocol_error("Invalid channel delivery receipts"));
            };
            delivered.insert(event_id.to_owned(), Value::Array(receipts.clone()));
            claimed.push(
                json!({"rowKey":row["key"],"version":row["version"],"eventId":event_id,
                "entry":{"disposition":disposition,"event":github_wire(stored)}}),
            );
        }
        if rows.len() < STORAGE_LIST_PAGE_SIZE {
            break;
        }
        let last = rows
            .last()
            .and_then(|row| row["key"].as_str())
            .unwrap_or_default();
        if last <= after.as_str() {
            return Err(protocol_error("Pending channel event page did not advance"));
        }
        after = last.to_owned();
    }

    let projections: Map<String, Value> = threads
        .iter()
        .map(|(key, row)| (key.clone(), row["value"].clone()))
        .collect();
    claimed.sort_by(|left, right| {
        let left = &left["entry"]["event"];
        let right = &right["entry"]["event"];
        left["sent_at_ms"]
            .as_i64()
            .cmp(&right["sent_at_ms"].as_i64())
            .then_with(|| left["event_id"].as_str().cmp(&right["event_id"].as_str()))
    });
    let routable = claimed
        .iter()
        .map(|claim| {
            json!({
                "event_id":claim["eventId"],"thread":claim["entry"]["event"]["thread"],
                "disposition":claim["entry"]["disposition"],
            })
        })
        .collect::<Vec<_>>();
    let delivered = Value::Object(delivered);
    let units = runtime::plan_routing_units(
        &routable,
        &Value::Object(projections.clone()),
        &delivered,
        router,
    );
    let mut plans = Vec::new();
    for unit in units {
        let destination = unit["conversation_id"].as_str().unwrap_or_default();
        if !verified_destinations.contains_key(destination) {
            verified_destinations
                .insert(destination.to_owned(), conversation(client, destination)?);
        }
        let Some(target) = &verified_destinations[destination] else {
            continue;
        };
        let indices = unit["indices"]
            .as_array()
            .expect("channel routing unit indices");
        let mut events = indices
            .iter()
            .filter_map(Value::as_u64)
            .map(|index| &claimed[index as usize])
            .collect::<Vec<_>>();
        let rendered = if unit["observe"].is_object() {
            let subscribers = unit["observe"]["subscribers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            // C3's notice states that subscribers already accepted the
            // events. A projected plan alone does not establish that fact.
            events.retain(|event| {
                let event_id = event["eventId"].as_str().unwrap_or_default();
                subscribers.iter().all(|subscriber| {
                    delivered[event_id]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|receipt| {
                            receipt["conversationId"] == subscriber.as_str()
                                && receipt["kind"] == "turn"
                                && matches!(
                                    receipt["dispatch"].as_str(),
                                    Some("started" | "steered" | "queued")
                                )
                        })
                })
            });
            if events.is_empty() {
                continue;
            }
            let ids = events
                .iter()
                .filter_map(|event| event["eventId"].as_str())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            delivery::observe_router_payload(
                unit["observe"]["thread"].as_str().unwrap_or_default(),
                &ids,
                &subscribers,
            )
        } else {
            let entries: Vec<Value> = events.iter().map(|event| event["entry"].clone()).collect();
            let projections_val = Value::Object(projections.clone());
            let empty_quotes = HashMap::new();
            let empty_spilled = HashMap::new();
            delivery::build_delivery(
                &entries,
                &projections_val,
                &github.uid,
                destination,
                if destination == router {
                    Some(&account["value"])
                } else {
                    None
                },
                &empty_quotes,
                &empty_spilled,
                8000,
            )
            .map_err(|_| protocol_error("Cannot render pending channel event delivery"))?
            .to_delivery_json()
        };
        let mut thread_versions = Map::new();
        for event in &events {
            let thread = event["entry"]["event"]["thread"]
                .as_str()
                .unwrap_or_default();
            thread_versions.insert(thread.to_owned(), threads[thread]["version"].clone());
        }
        plans.push(json!({
            "conversationId":destination, "conversationRevision":target["metadata"]["rev"],
            "kind":if unit["observe"].is_object() { "observation" } else { "turn" },
            "events":events.iter().map(|event| json!({"rowKey":event["rowKey"],"version":event["version"],"eventId":event["eventId"]})).collect::<Vec<_>>(),
            "threadVersions":thread_versions, "payload":rendered, "observation":unit["observe"],
        }));
    }
    Ok(json!({
        "state":"planned", "ownerUserId":owner, "tenantId":client.tenant_id(),
        "bindingKey":binding_key, "bindingVersion":binding["version"], "accountVersion":account["version"],
        "plans":plans,
    }))
}

fn record(client: &StorageV2Client, namespace: &str, key: &str) -> StorageResult<Value> {
    let args = json!({"namespace":namespace,"key":key});
    client.query("record.get", args.as_object(), None, None)
}

fn conversation(client: &StorageV2Client, id: &str) -> StorageResult<Option<Value>> {
    if id.is_empty() || id.chars().count() > 256 || id.contains(char::is_control) {
        return Ok(None);
    }
    let args = json!({"conv_id":id,"derive_messages":false});
    let value = match client.query("conversation.get", args.as_object(), None, None) {
        Ok(value) => value,
        Err(error) if error.code == "database_not_found" => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(settings) = value["metadata"]["settings"].as_object() else {
        return Ok(None);
    };
    if ["archived", "readOnly"].into_iter().any(|field| {
        !matches!(
            settings.get(field),
            None | Some(Value::Null | Value::Bool(false))
        )
    }) {
        return Ok(None);
    }
    if value["metadata"]["id"] != id || !value["metadata"]["rev"].is_u64() {
        return Err(StorageError::new(
            "database_integrity",
            "Pending channel target mismatched its conversation",
        ));
    }
    Ok(Some(value))
}

fn github_wire(stored: &Value) -> Value {
    json!({"event_id":stored["eventId"],"thread":stored["thread"],
        "sender_id":stored["senderId"],"sender_name":stored["senderName"],"sender_kind":stored["senderKind"],
        "text":stored["text"],"sent_at_ms":stored["sentAtMs"],"mentioned_ids":stored["mentionedIds"],
        "mentions_all":stored["mentionsAll"],"reply_to_external_id":stored["replyToExternalId"],
        "reply_to_sender_id":stored["replyToSenderId"],"url":stored["url"],"media":[]})
}
