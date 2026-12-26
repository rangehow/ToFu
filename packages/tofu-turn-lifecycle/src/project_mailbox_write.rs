//! Append an immutable project message using the existing ticket and locator protocol.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

use crate::{mailbox_progress_ops::validate_submit_same, project_domain::claim_locator};

pub trait MailboxStore {
    type Error;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, Self::Error>;
    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, Self::Error>;
    fn retryable(error: &Self::Error) -> bool;
    fn error(&self, code: &str, detail: &str) -> Self::Error;
}

static CONTRACT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../contracts/project_messages_v1.json"))
        .expect("valid project message contract")
});

pub fn mailbox_namespace() -> &'static str {
    CONTRACT["namespace"]
        .as_str()
        .expect("project mailbox namespace")
}

pub fn limit(name: &str) -> usize {
    CONTRACT["limits"][name]
        .as_u64()
        .expect("project message limit") as usize
}

pub fn append<M: MailboxStore>(
    store: &M,
    mailbox: &str,
    binding: &Value,
    prepared: &Value,
) -> Result<Value, M::Error> {
    let namespace = mailbox_namespace();
    let id = prepared["message_id"]
        .as_str()
        .ok_or_else(|| store.error("database_integrity", "No project message ID"))?;
    let key = format!("{mailbox}:message:{id}");
    let void = json!({"void":true});
    let mut past_void = 0;
    // Retry the read in place, including after a lost CAS race where we still
    // need the winning locator to decide whether to void our ticket.
    let read_locator = |remaining: &mut usize| loop {
        match store.get(namespace, &key) {
            Err(error) if *remaining > 0 && M::retryable(&error) => *remaining -= 1,
            result => return result,
        }
    };
    // A claimed ticket can still be empty after a transient write failure.
    // Recheck the locator on the next attempt in case the reader voided it
    // or already moved the original into a segment.
    let try_fill_claim =
        |ticket, remaining: usize| match fill(store, mailbox, ticket, &prepared["message"]) {
            Err(error) if remaining > 0 && M::retryable(&error) => Ok(None),
            result => result.map(Some),
        };
    let mut remaining = limit("casAttempts");
    while remaining > 0 {
        remaining -= 1;
        let locator = read_locator(&mut remaining)?;
        let version = if locator.is_null() {
            0
        } else {
            locator["version"]
                .as_u64()
                .filter(|&v| v > 0)
                .ok_or_else(|| {
                    store.error(
                        "database_integrity",
                        "Invalid observation mailbox locator version",
                    )
                })?
        };
        if !locator.is_null() {
            let (kind, number) = claim_locator(&locator["value"]).map_err(|_| {
                store.error("database_integrity", "Invalid observation mailbox locator")
            })?;
            let ticket = u64::try_from(number).map_err(|_| {
                store.error("database_integrity", "Invalid observation mailbox position")
            })?;
            if kind == "segment" {
                return observed_in_segment(store, mailbox, binding, ticket, id, prepared);
            }
            if ticket != past_void {
                let Some(value) = try_fill_claim(ticket, remaining)? else {
                    continue;
                };
                if value != void {
                    return validate_receipt(store, prepared, value);
                }
                past_void = ticket;
            }
        }

        let ticket_key = format!("{mailbox}:tickets");
        let digest = Sha256::digest(format!("{mailbox}:{id}:{past_void}"));
        // A lost ticket acknowledgment is recoverable only by replaying the
        // same command. The counter itself may already name a later sender.
        let receipt = match store.put(
            namespace,
            &ticket_key,
            &json!({"messageId":id}),
            None,
            Some(&format!("project-message-ticket:{digest:x}")),
        ) {
            Err(error) if remaining > 0 && M::retryable(&error) => continue,
            result => result?,
        };
        let ticket = receipt
            .as_ref()
            .and_then(|receipt| receipt["version"].as_u64())
            .filter(|ticket| *ticket > 0)
            .ok_or_else(|| {
                store.error("database_integrity", "Invalid observation mailbox ticket")
            })?;
        let claim = json!({"ticket":ticket});
        // An uncertain CAS may have committed. Re-read the locator before
        // deciding which ticket to fill, and only void a confirmed conflict.
        let claimed = match store.put(namespace, &key, &claim, Some(version), None) {
            Err(error) if remaining > 0 && M::retryable(&error) => continue,
            result => result?,
        };
        if claimed.is_none() && read_locator(&mut remaining)?["value"] != claim {
            loop {
                match fill(store, mailbox, ticket, &void) {
                    Ok(_) => break,
                    Err(error) if remaining > 0 && M::retryable(&error) => {
                        remaining -= 1;
                    }
                    Err(error) => return Err(error),
                }
            }
            continue;
        }
        let Some(value) = try_fill_claim(ticket, remaining)? else {
            continue;
        };
        if value != void {
            return validate_receipt(store, prepared, value);
        }
        past_void = ticket;
    }
    Err(store.error(
        "database_conflict",
        "Project message mailbox append remains uncertain",
    ))
}

fn observed_in_segment<M: MailboxStore>(
    store: &M,
    mailbox: &str,
    binding: &Value,
    segment: u64,
    id: &str,
    prepared: &Value,
) -> Result<Value, M::Error> {
    let namespace = mailbox_namespace();
    let head = store.get(namespace, mailbox)?;
    let sealed = head["value"]["sealed"].as_u64().unwrap_or_default();
    if &head["value"]["binding"] != binding || segment > sealed {
        return Err(store.error(
            "database_integrity",
            "Project message locator escaped its mailbox",
        ));
    }
    let row = if segment < sealed {
        store.get(namespace, &format!("{mailbox}:segment:{segment}"))?
    } else {
        head
    };
    if &row["value"]["binding"] != binding {
        return Err(store.error(
            "database_integrity",
            "Project message segment escaped its mailbox",
        ));
    }
    let old = row["value"]
        .get("open")
        .or_else(|| row["value"].get("messages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|message| message["id"] == id);
    let Some(old) = old else {
        return Err(store.error(
            "database_conflict",
            "Project message locator has no confirmed original",
        ));
    };
    validate_receipt(store, prepared, old.clone())
}

fn validate_receipt<M: MailboxStore>(
    store: &M,
    prepared: &Value,
    old: Value,
) -> Result<Value, M::Error> {
    validate_submit_same(
        &json!({"old":old,"message_id":prepared["message_id"],"body":prepared["body"]}),
    )
    .map_err(|_| {
        store.error(
            "database_integrity",
            "Project message mailbox body does not match its receipt",
        )
    })
}

fn fill<M: MailboxStore>(
    store: &M,
    mailbox: &str,
    ticket: u64,
    content: &Value,
) -> Result<Value, M::Error> {
    let namespace = mailbox_namespace();
    let key = format!("{mailbox}:arrival:{ticket}");
    match store.put(namespace, &key, content, Some(0), None) {
        Ok(Some(_)) => Ok(content.clone()),
        Ok(None) => Ok(store.get(namespace, &key)?["value"].clone()),
        Err(error) if M::retryable(&error) => {
            let read = store.get(namespace, &key)?;
            if read.is_null() {
                return Err(error);
            }
            Ok(read["value"].clone())
        }
        Err(error) => Err(error),
    }
}
