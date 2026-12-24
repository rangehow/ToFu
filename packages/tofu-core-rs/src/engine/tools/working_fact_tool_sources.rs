//! Bounded metadata for exact tool observations in the issuing Turn attempt.
//! Durable task-log events retain the result bytes and private quote evidence.

use super::storage_tools::StorageToolContext;
use crate::engine::types::{ToolCall, ToolRun};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
use tofu_memory::working_facts::{canonical_digest, tool_source_page_size};
use tofu_storage_client::StorageError;

struct Started {
    round: u32,
    call: String,
    tool: String,
    version: String,
    archive: Option<Archive>,
}

#[derive(Clone)]
struct Archive {
    id: String,
    preview_version: String,
}

#[derive(Clone)]
struct Receipt {
    descriptor: Value,
    sequence: u64,
    round: u32,
    result_id: String,
    archive: Option<Archive>,
}

#[derive(Default)]
struct Bank {
    started: VecDeque<Started>,
    settled: VecDeque<Receipt>,
}

pub(super) struct ToolSources {
    capacity: usize,
    bank: Mutex<Bank>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Quote {
    Unavailable,
    Missing,
    Exact(Value),
}

impl ToolSources {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            bank: Mutex::new(Bank::default()),
        }
    }

    /// Capture evidence from an actual canonical tool invocation. Speculative
    /// cache hits and fact-tool results do not enter this bank.
    pub(super) fn stage(&self, round: u32, call: &ToolCall, run: &ToolRun) {
        if matches!(
            call.name.as_str(),
            "read_working_facts" | "record_working_fact"
        ) || !valid_name(&call.name)
            || !valid_name(&call.id)
        {
            return;
        }
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            return;
        };
        if output.trim().is_empty() || is_result_reference(output) {
            return;
        }
        let mut bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        bank.started
            .retain(|entry| entry.round != round || entry.call != call.id);
        retain_newest(
            &mut bank.started,
            Started {
                round,
                call: call.id.clone(),
                tool: call.name.clone(),
                version: digest(output),
                archive: None,
            },
            self.capacity,
        );
    }

    pub(super) fn attach_archive(
        &self,
        round: u32,
        call: &ToolCall,
        artifact: &str,
        content: &str,
        preview: &str,
    ) {
        let version = digest(content);
        let mut bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = bank
            .started
            .iter_mut()
            .find(|entry| entry.round == round && entry.call == call.id && entry.tool == call.name)
        else {
            return;
        };
        if entry.version == version {
            entry.archive = Some(Archive {
                id: artifact.to_owned(),
                preview_version: digest(preview),
            });
        }
    }

    pub(super) fn publish(&self, event: &Value, sequence: u64) {
        let (Some(round), Some(call), Some(tool), Some(task), Some(content)) = (
            event["roundNum"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok()),
            event["toolCallId"].as_str(),
            event["toolName"].as_str(),
            event["taskId"].as_str(),
            event["toolContent"].as_str(),
        ) else {
            return;
        };
        let mut bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        let Some(index) = bank
            .started
            .iter()
            .position(|entry| entry.round == round && entry.call == call)
        else {
            return;
        };
        let entry = bank.started.remove(index).expect("located tool invocation");
        let carrier_version = entry
            .archive
            .as_ref()
            .map_or(entry.version.as_str(), |archive| {
                archive.preview_version.as_str()
            });
        if event["isError"] != false
            || entry.tool != tool
            || carrier_version != digest(content)
            || sequence == 0
        {
            return;
        }
        let result_id = canonical_digest(&json!([task, round, call, sequence]));
        let id = format!("tool_{result_id}");
        let descriptor = json!({
            "kind":"tool_result", "id":id, "version":entry.version,
            "toolName":tool, "toolCallId":call,
            "observedAt":crate::engine::serve::now_unix_ms(),
            "sourceCoverage":"unknown", "temporality":"historical_execution",
        });
        bank.settled.retain(|row| row.descriptor["id"] != id);
        retain_newest(
            &mut bank.settled,
            Receipt {
                descriptor,
                sequence,
                round,
                result_id,
                archive: entry.archive,
            },
            self.capacity,
        );
    }

    pub(super) fn page(&self, cursor: &str) -> Result<(Vec<Value>, String), &'static str> {
        let bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        let mut rows = bank.settled.iter().rev();
        if !cursor.is_empty() && !rows.any(|row| row.descriptor["id"] == cursor) {
            return Err("Tool source cursor expired; request the latest page");
        }
        let descriptors: Vec<_> = (&mut rows)
            .take(tool_source_page_size())
            .map(|row| row.descriptor.clone())
            .collect();
        let next = if rows.next().is_some() {
            descriptors
                .last()
                .and_then(|row| row["id"].as_str())
                .unwrap_or("")
                .to_owned()
        } else {
            String::new()
        };
        Ok((descriptors, next))
    }

    pub(super) fn verify(
        &self,
        ctx: &StorageToolContext<'_>,
        source: &Value,
        deadline: Duration,
    ) -> Result<Quote, StorageError> {
        let started = Instant::now();
        let task = ctx.task_id;
        let Some(asserted) = source.as_object() else {
            return Ok(Quote::Unavailable);
        };
        let receipt = {
            let bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
            bank.settled
                .iter()
                .find(|row| {
                    let descriptor = row.descriptor.as_object().expect("issued tool descriptor");
                    descriptor.len() + 1 == asserted.len()
                        && descriptor
                            .iter()
                            .all(|(field, value)| asserted.get(field) == Some(value))
                })
                .cloned()
        };
        let Some(receipt) = receipt else {
            return Ok(Quote::Unavailable);
        };
        // Read the one acknowledged task-log event. Owner scoping is enforced
        // by the same event reader used for the conversation stream.
        let payload = Map::from_iter([
            ("task_id".into(), task.into()),
            ("user_id".into(), ctx.owner_user_id.into()),
            ("after_sequence".into(), (receipt.sequence - 1).into()),
            ("limit".into(), 1.into()),
        ]);
        let result = ctx.client.query_with_wait(
            "event.list",
            Some(&payload),
            Some(deadline),
            None,
            false,
        )?;
        let row = &result[0];
        let event = &row["event"];
        if row["sequence"] != receipt.sequence
            || event["taskId"] != task
            || event["type"] != "tool_complete"
            || event["isError"] != false
            || event["toolCallId"] != source["toolCallId"]
            || event["toolName"] != source["toolName"]
            || event["roundNum"] != u64::from(receipt.round)
        {
            return Ok(Quote::Unavailable);
        }
        let Some(content) = event["toolContent"].as_str() else {
            return Ok(Quote::Unavailable);
        };
        let Some(quote) = source["quote"].as_str() else {
            return Ok(Quote::Unavailable);
        };
        if let Some(archive) = &receipt.archive {
            if archive.preview_version != digest(content) {
                return Ok(Quote::Unavailable);
            }
            let lookup = tofu_contracts::tool_archive_records::request(
                ctx.owner_user_id,
                ctx.conversation_id,
                &archive.id,
            );
            let body = ctx.client.query_with_wait(
                "record.get",
                Some(&lookup),
                Some(deadline.saturating_sub(started.elapsed())),
                None,
                false,
            )?;
            let row = &body["value"];
            if row["key"] != archive.id
                || row["owner_user_id"] != ctx.owner_user_id
                || row["conversation_id"] != ctx.conversation_id
                || row["task_id"] != task
                || row["tool_call_id"] != source["toolCallId"]
                || row["tool_name"] != source["toolName"]
                || row["content_sha256"] != source["version"]
            {
                return Ok(Quote::Unavailable);
            }
            let Some(body) = row["content"]
                .as_str()
                .filter(|text| source["version"] == digest(text))
            else {
                return Ok(Quote::Unavailable);
            };
            if !body.contains(quote) {
                return Ok(Quote::Missing);
            }
        } else {
            if source["version"] != digest(content) {
                return Ok(Quote::Unavailable);
            }
            if !content.contains(quote) {
                return Ok(Quote::Missing);
            }
        }
        Ok(Quote::Exact(
            json!({"taskId":task,"resultId":receipt.result_id}),
        ))
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 200
}

fn retain_newest<T>(rows: &mut VecDeque<T>, row: T, capacity: usize) {
    rows.push_back(row);
    while rows.len() > capacity {
        rows.pop_front();
    }
}

fn digest(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

fn is_result_reference(output: &str) -> bool {
    if !output.contains("\"toolResultRef\"") && !output.contains("\"toolArtifactRef\"") {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(output) else {
        return false;
    };
    value.get("toolResultRef").is_some() || value.get("toolArtifactRef").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_acknowledged_invocation_issues_a_descriptor() {
        let sources = ToolSources::new(2);
        let call = ToolCall {
            id: "call-1".into(),
            name: "read_files".into(),
            arguments: "{}".into(),
        };
        let run = ToolRun::Finished {
            output: "Exact inline evidence".into(),
            is_error: false,
        };
        let mut event = json!({
            "type":"tool_complete", "taskId":"task", "roundNum":1,
            "toolCallId":"call-1", "toolName":"read_files", "isError":false,
            "toolContent":"Redacted inline evidence",
        });

        sources.publish(&event, 7);
        assert!(sources.page("").unwrap().0.is_empty());

        sources.stage(1, &call, &run);
        sources.publish(&event, 7);
        assert!(sources.page("").unwrap().0.is_empty());

        sources.stage(1, &call, &run);
        event["toolContent"] = json!("Exact inline evidence");
        sources.publish(&event, 9);
        let (page, cursor) = sources.page("").unwrap();
        assert!(cursor.is_empty());
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["version"], digest("Exact inline evidence"));
        assert_eq!(page[0]["sourceCoverage"], "unknown");
        assert_eq!(page[0]["toolCallId"], "call-1");
        assert_eq!(
            sources.page(page[0]["id"].as_str().unwrap()).unwrap(),
            (Vec::new(), String::new())
        );
        let bad_cursor_err = sources.page("never-issued").unwrap_err();
        assert!(
            bad_cursor_err.contains("cursor") || bad_cursor_err.contains("never-issued"),
            "unexpected invalid cursor error: {bad_cursor_err}"
        );
    }
}
