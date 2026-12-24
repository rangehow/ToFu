//! Pure in-memory [`LedgerStore`] backed by ordered `BTreeMap` maps.
//!
//! Enables standalone/headless `AgentRunner` sessions (`tofu run` / `tofu chat`)
//! to run the exact same unified context-ledger engine (`l1_skeleton`,
//! `reconcile_watermarks`, `context_compiler`, `ops`) without a daemon or
//! database while preserving strict lexicographical scan order, prefix
//! retirement, reverse inverted-index lookup, and owner isolation.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde_json::Value;

use super::{LedgerStore, LegacyArchiveMirror};

/// In-memory transactional [`LedgerStore`] with zero external I/O.
#[derive(Debug, Clone, Default)]
pub struct MemoryLedgerStore {
    tenant_id: String,
    docs: BTreeMap<(String, String), (Value, u64)>,
    raw: BTreeMap<(String, String), Vec<u8>>,
    archive_mirrors: BTreeMap<String, LegacyArchiveMirror>,
}

impl MemoryLedgerStore {
    pub fn new(tenant_id: impl Into<String>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            ..Self::default()
        }
    }

    pub fn clear(&mut self) {
        self.docs.clear();
        self.raw.clear();
        self.archive_mirrors.clear();
    }

    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    pub fn archive_mirrors(&self) -> &BTreeMap<String, LegacyArchiveMirror> {
        &self.archive_mirrors
    }
}

impl LedgerStore for MemoryLedgerStore {
    fn tenant_id_str(&self) -> String {
        self.tenant_id.clone()
    }

    fn read_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<(Value, u64)>> {
        Ok(self
            .docs
            .get(&(namespace.to_owned(), logical_key.to_owned()))
            .cloned())
    }

    fn write_doc(
        &mut self,
        namespace: &str,
        logical_key: &str,
        value: &Value,
        _updated_at_ms: u64,
    ) -> io::Result<()> {
        let key = (namespace.to_owned(), logical_key.to_owned());
        let next_ver = self
            .docs
            .get(&key)
            .map(|(_, ver)| ver.saturating_add(1))
            .unwrap_or(1);
        self.docs.insert(key, (value.clone(), next_ver));
        Ok(())
    }

    fn delete_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<()> {
        self.docs
            .remove(&(namespace.to_owned(), logical_key.to_owned()));
        Ok(())
    }

    fn scan_doc_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>> {
        let mut results = Vec::new();
        let ns_owned = namespace.to_owned();
        let lower_key = match logical_start {
            Some(start) if !logical_prefix.is_empty() && logical_prefix > start => {
                logical_prefix.to_owned()
            }
            Some(start) => start.to_owned(),
            None => logical_prefix.to_owned(),
        };
        let range = (ns_owned.clone(), lower_key)..;
        for ((ns, key), (val, _)) in self.docs.range(range) {
            if ns != &ns_owned {
                break;
            }
            if !logical_prefix.is_empty() && !key.starts_with(logical_prefix) {
                break;
            }
            if let Some(end) = logical_end {
                if key.as_str() >= end {
                    break;
                }
            }
            let encoded_len = serde_json::to_vec(val)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?
                .len();
            if encoded_len > maximum_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stored ledger document exceeds scan maximum_bytes",
                ));
            }
            results.push((key.clone(), val.clone()));
        }
        Ok(results)
    }

    fn has_any_in_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<bool> {
        let ns_owned = namespace.to_owned();
        let range = (ns_owned.clone(), logical_prefix.to_owned())..;
        Ok(self
            .docs
            .range(range)
            .next()
            .is_some_and(|((ns, key), _)| ns == &ns_owned && key.starts_with(logical_prefix)))
    }

    fn retire_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<()> {
        let doc_keys: Vec<(String, String)> = self
            .docs
            .keys()
            .filter(|(ns, key)| ns.as_str() == namespace && key.starts_with(logical_prefix))
            .cloned()
            .collect();
        for key in doc_keys {
            self.docs.remove(&key);
        }
        let raw_keys: Vec<(String, String)> = self
            .raw
            .keys()
            .filter(|(ns, key)| ns.as_str() == namespace && key.starts_with(logical_prefix))
            .cloned()
            .collect();
        for key in raw_keys {
            self.raw.remove(&key);
        }
        Ok(())
    }

    fn put_raw(&mut self, namespace: &str, logical_key: &str, value: &[u8]) -> io::Result<()> {
        self.raw.insert(
            (namespace.to_owned(), logical_key.to_owned()),
            value.to_vec(),
        );
        Ok(())
    }

    fn get_raw_exists(&mut self, namespace: &str, logical_key: &str) -> io::Result<bool> {
        Ok(self
            .raw
            .contains_key(&(namespace.to_owned(), logical_key.to_owned())))
    }

    fn scan_raw_keys_reverse(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        limit: usize,
    ) -> io::Result<Vec<String>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let ns_owned = namespace.to_owned();
        let lower = (ns_owned.clone(), logical_prefix.to_owned());
        let mut keys = Vec::new();
        for ((ns, key), _) in self.raw.range(lower..) {
            if ns != &ns_owned || !key.starts_with(logical_prefix) {
                break;
            }
            keys.push(key.clone());
        }
        keys.reverse();
        keys.truncate(limit);
        Ok(keys)
    }

    fn doc_logical_bytes(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<u64>> {
        let Some((val, _)) = self
            .docs
            .get(&(namespace.to_owned(), logical_key.to_owned()))
        else {
            return Ok(None);
        };
        let encoded = serde_json::to_vec(val)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(Some(encoded.len() as u64))
    }

    fn read_working_facts_doc(&mut self, _digest: &str) -> io::Result<Option<Value>> {
        Ok(None)
    }

    fn latest_legacy_compaction_summary(
        &mut self,
        _conversation_id: &str,
    ) -> io::Result<Option<String>> {
        Ok(None)
    }

    fn mirror_episode_archive(&mut self, mirror: LegacyArchiveMirror) -> io::Result<()> {
        self.archive_mirrors
            .insert(mirror.archive_id.clone(), mirror);
        Ok(())
    }

    fn delete_ledger_archive_mirrors(
        &mut self,
        conversation_id: &str,
        archive_ids: &BTreeSet<String>,
    ) -> io::Result<u64> {
        let mut removed = 0u64;
        self.archive_mirrors.retain(|id, mirror| {
            let drop_row = mirror.conversation_id == conversation_id && archive_ids.contains(id);
            if drop_row {
                removed = removed.saturating_add(1);
            }
            !drop_row
        });
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_ledger::ops::{parse, reset_frame, LedgerOwner};
    use crate::context_ledger::span_ledger::FrameId;
    use serde_json::json;

    #[test]
    fn memory_ledger_store_supports_l1_superseding_and_lossless_recall() {
        let mut store = MemoryLedgerStore::new("standalone");
        let owner_id = 1u64;
        let conv = "headless-l1-test";
        let big_v1 = format!("fn alpha() {{ /* {} */ }}\n", "x".repeat(6000));
        let big_v2 = format!("fn alpha() {{ /* {} */ }}\n", "y".repeat(6000));

        // Append user + repeated full reads of the same file across turn groups
        // inside a tight budget so L1 high-water sweep tombstones the stale read.
        let mut append = |spans: Value| -> Value {
            let mut payload = serde_json::Map::new();
            payload.insert("owner_user_id".into(), json!(owner_id));
            payload.insert("conversation_id".into(), json!(conv));
            payload.insert("frame_id".into(), json!(0));
            payload.insert("b_hist_tokens".into(), json!(4096));
            payload.insert("policy".into(), json!("coding_react"));
            payload.insert("spans".into(), spans);
            let op = parse("turn.ledger.append_group", &payload, owner_id)
                .unwrap()
                .unwrap();
            op.execute_on(&mut store).unwrap()
        };

        append(json!([{"role": "user", "content_text": "Inspect and update src/lib.rs"}]));
        let r1 = append(json!([
            {
                "role": "assistant",
                "content_text": "Reading src/lib.rs",
                "tool_calls": [{"id": "c1", "name": "read_file", "arguments_json": r#"{"path":"src/lib.rs"}"#}]
            },
            {
                "role": "tool_result",
                "tool_call_id": "c1",
                "tool_name": "read_file",
                "tool_arguments_json": r#"{"path":"src/lib.rs"}"#,
                "is_error": false,
                "content_text": big_v1
            }
        ]));
        let first_read_seq = r1["seq_end"].as_u64().unwrap();
        append(json!([
            {
                "role": "assistant",
                "content_text": "Editing src/lib.rs",
                "tool_calls": [{"id": "c2", "name": "edit_file", "arguments_json": r#"{"path":"src/lib.rs","target":"x","replacement":"y"}"#}]
            },
            {
                "role": "tool_result",
                "tool_call_id": "c2",
                "tool_name": "edit_file",
                "tool_arguments_json": r#"{"path":"src/lib.rs","target":"x","replacement":"y"}"#,
                "is_error": false,
                "content_text": "Edited src/lib.rs"
            }
        ]));
        append(json!([
            {
                "role": "assistant",
                "content_text": "Re-reading src/lib.rs",
                "tool_calls": [{"id": "c3", "name": "read_file", "arguments_json": r#"{"path":"src/lib.rs"}"#}]
            },
            {
                "role": "tool_result",
                "tool_call_id": "c3",
                "tool_name": "read_file",
                "tool_arguments_json": r#"{"path":"src/lib.rs"}"#,
                "is_error": false,
                "content_text": big_v2
            }
        ]));

        let mut compile_payload = serde_json::Map::new();
        compile_payload.insert("owner_user_id".into(), json!(owner_id));
        compile_payload.insert("conversation_id".into(), json!(conv));
        compile_payload.insert("frame_id".into(), json!(0));
        compile_payload.insert("mode".into(), json!("normal"));
        compile_payload.insert("system_prompt".into(), json!("System"));
        let compiled = parse("turn.ledger.compile_view", &compile_payload, owner_id)
            .unwrap()
            .unwrap()
            .execute_on(&mut store)
            .unwrap();
        let msgs = compiled["messages"].as_array().unwrap();
        let first_tool_content = msgs
            .iter()
            .find(|m| m["kind"] == "tool_result" && m["tool_call_id"] == "c1")
            .and_then(|m| m["content"].as_str())
            .expect("first read_file tool result present");
        assert!(
            first_tool_content.contains("SupersededReceipt"),
            "stale read_file should be tombstoned after sweep: {first_tool_content}"
        );

        // Lossless recall_span still recovers the original content verbatim.
        let mut recall_payload = serde_json::Map::new();
        recall_payload.insert("owner_user_id".into(), json!(owner_id));
        recall_payload.insert("conversation_id".into(), json!(conv));
        recall_payload.insert("frame_id".into(), json!(0));
        recall_payload.insert("seq_start".into(), json!(first_read_seq));
        recall_payload.insert("seq_end".into(), json!(first_read_seq));
        let recalled = parse("turn.ledger.recall_span", &recall_payload, owner_id)
            .unwrap()
            .unwrap()
            .execute_on(&mut store)
            .unwrap();
        assert!(recalled["page_text"]
            .as_str()
            .unwrap()
            .contains(&"x".repeat(64)));

        // Reset frame retires all spans cleanly.
        let owner = LedgerOwner {
            owner_user_id: owner_id,
            conversation_id: conv.to_owned(),
            frame_id: FrameId(0),
        };
        reset_frame(&mut store, &owner, 1).unwrap();
        let after_reset = parse("turn.ledger.compile_view", &compile_payload, owner_id)
            .unwrap()
            .unwrap()
            .execute_on(&mut store)
            .unwrap();
        assert_eq!(after_reset["messages"].as_array().unwrap().len(), 1);
    }
}
