//! Bounded streaming JSON-array member parser and page packer for frozen transcripts.

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::codecs::{
    canonical_json_utf8, decode_archived_message_sequence_from_storage, ArchivedMessageLimits,
};
use crate::rpc::{RpcError, RpcResult, RpcState};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArrayState {
    Start,
    First,
    Member,
    Object,
    Separator,
    Done,
}

pub struct TranscriptStream {
    state: ArrayState,
    total: usize,
    max_source_bytes: usize,
    decode_codec: bool,
    pending: Vec<u8>,
    depth: usize,
    in_string: bool,
    escaped_offset: Option<usize>,
}

impl TranscriptStream {
    pub fn new(max_source_bytes: usize, decode_codec: bool) -> Self {
        Self {
            state: ArrayState::Start,
            total: 0,
            max_source_bytes,
            decode_codec,
            pending: Vec::new(),
            depth: 0,
            in_string: false,
            escaped_offset: None,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> RpcResult<Vec<Value>> {
        let base = self.total;
        self.total = self.total.saturating_add(chunk.len());
        if self.total > self.max_source_bytes {
            return Err(RpcError::new(
                "MigrationSourceError",
                "frozen transcript exceeds source byte budget",
            ));
        }
        let mut members: Vec<Value> = Vec::new();
        let mut pos = 0usize;
        while pos < chunk.len() {
            if self.state == ArrayState::Object {
                let mut end: Option<usize> = None;
                for (rel_idx, &b) in chunk[pos..].iter().enumerate() {
                    let abs_idx = pos + rel_idx;
                    let offset = base + abs_idx;
                    if self.in_string {
                        if self.escaped_offset == Some(offset) {
                            continue;
                        }
                        if b == b'\\' {
                            self.escaped_offset = Some(offset + 1);
                        } else if b == b'"' {
                            self.in_string = false;
                        }
                    } else if b == b'"' {
                        self.in_string = true;
                    } else if b == b'{' || b == b'[' {
                        self.depth += 1;
                    } else if b == b'}' || b == b']' {
                        self.depth = self.depth.saturating_sub(1);
                        if self.depth == 0 {
                            end = Some(abs_idx + 1);
                            break;
                        }
                    }
                }
                match end {
                    None => {
                        self.pending.extend_from_slice(&chunk[pos..]);
                        break;
                    }
                    Some(end_idx) => {
                        self.pending.extend_from_slice(&chunk[pos..end_idx]);
                        let val: Value = serde_json::from_slice(&self.pending).map_err(|_| {
                            RpcError::new(
                                "MigrationSourceError",
                                "frozen transcript encoding is invalid",
                            )
                        })?;
                        if !val.is_object() {
                            return Err(RpcError::new(
                                "MigrationSourceError",
                                "frozen transcript member is not an object",
                            ));
                        }
                        self.pending.clear();
                        pos = end_idx;
                        self.state = ArrayState::Separator;
                        if self.decode_codec {
                            let decoded = decode_archived_message_sequence_from_storage(
                                &Value::Array(vec![val]),
                                ArchivedMessageLimits::default(),
                            )
                            .map_err(|_| {
                                RpcError::new(
                                    "MigrationSourceError",
                                    "frozen transcript message codec is invalid",
                                )
                            })?;
                            if let Some(first) = decoded.into_iter().next() {
                                members.push(first);
                            }
                        } else {
                            members.push(val);
                        }
                        continue;
                    }
                }
            }
            let b = chunk[pos];
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                pos += 1;
                continue;
            }
            match (self.state, b) {
                (ArrayState::Start, b'[') => self.state = ArrayState::First,
                (ArrayState::First, b']') => self.state = ArrayState::Done,
                (ArrayState::First | ArrayState::Member, b'{') => {
                    self.state = ArrayState::Object;
                    continue;
                }
                (ArrayState::Separator, b',') => self.state = ArrayState::Member,
                (ArrayState::Separator, b']') => self.state = ArrayState::Done,
                _ => {
                    return Err(RpcError::new(
                        "MigrationSourceError",
                        "frozen transcript array structure is invalid",
                    ));
                }
            }
            pos += 1;
        }
        Ok(members)
    }

    pub fn finish(self) -> RpcResult<()> {
        if self.state != ArrayState::Done {
            return Err(RpcError::new(
                "MigrationSourceError",
                "frozen transcript JSON is incomplete",
            ));
        }
        Ok(())
    }
}

pub struct TranscriptPager {
    max_page_bytes: usize,
    target_page_bytes: usize,
    max_pages: usize,
    max_decoded_bytes: usize,
    max_messages: usize,
    pending: Vec<u8>,
    page_count: usize,
    message_count: usize,
    start: usize,
    decoded_bytes: usize,
}

impl TranscriptPager {
    pub fn from_limits(limits: &Value) -> Self {
        Self {
            max_page_bytes: limits["maximumPageBytes"].as_u64().unwrap_or(1024 * 1024) as usize,
            target_page_bytes: limits["targetPageBytes"].as_u64().unwrap_or(256 * 1024) as usize,
            max_pages: limits["maximumPages"].as_u64().unwrap_or(4096) as usize,
            max_decoded_bytes: limits["maximumDecodedBytes"]
                .as_u64()
                .unwrap_or(256 * 1024 * 1024) as usize,
            max_messages: limits["maximumMessages"].as_u64().unwrap_or(100_000) as usize,
            pending: vec![b'['],
            page_count: 0,
            message_count: 0,
            start: 0,
            decoded_bytes: 0,
        }
    }

    fn flush_page(&mut self) -> RpcResult<Value> {
        self.pending.push(b']');
        let raw = std::mem::replace(&mut self.pending, vec![b'[']);
        self.decoded_bytes += raw.len();
        self.page_count += 1;
        if self.page_count > self.max_pages || self.decoded_bytes > self.max_decoded_bytes {
            return Err(RpcError::new(
                "MigrationSourceError",
                "frozen transcript exceeds native directory or byte budget",
            ));
        }
        let digest = hex::encode(Sha256::digest(&raw));
        let descriptor = json!({
            "start": self.start,
            "count": self.message_count,
            "bytes": raw.len(),
            "sha256": digest,
        });
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        self.start += self.message_count;
        self.message_count = 0;
        Ok(json!({"raw_b64": b64, "descriptor": descriptor}))
    }

    pub fn push_member(&mut self, member: &Value) -> RpcResult<Option<Value>> {
        let encoded = canonical_json_utf8(member)?;
        let enc_bytes = encoded.as_bytes();
        if enc_bytes.len() + 2 > self.max_page_bytes {
            return Err(RpcError::new(
                "MigrationSourceError",
                "frozen message exceeds native page byte budget",
            ));
        }
        let mut emitted = None;
        if self.message_count > 0
            && self.pending.len() + enc_bytes.len() + 2 > self.target_page_bytes
        {
            emitted = Some(self.flush_page()?);
        }
        if self.start + self.message_count >= self.max_messages {
            return Err(RpcError::new(
                "MigrationSourceError",
                "frozen transcript exceeds native message budget",
            ));
        }
        if self.message_count > 0 {
            self.pending.push(b',');
        }
        self.pending.extend_from_slice(enc_bytes);
        self.message_count += 1;
        Ok(emitted)
    }

    pub fn finish(&mut self) -> RpcResult<Option<Value>> {
        if self.message_count > 0 {
            Ok(Some(self.flush_page()?))
        } else {
            Ok(None)
        }
    }
}

pub fn dispatch(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "migration.transcript.stream.open" => {
            let max_bytes = payload["max_source_bytes"]
                .as_u64()
                .unwrap_or(256 * 1024 * 1024) as usize;
            let decode_codec = payload["decode_codec"].as_bool().unwrap_or(false);
            let id = state.alloc_handle();
            state
                .transcript_streams
                .insert(id, TranscriptStream::new(max_bytes, decode_codec));
            Ok(json!({"handle": id}))
        }
        "migration.transcript.stream.feed" => {
            let id = payload["handle"].as_u64().unwrap_or(0);
            let chunk_b64 = payload["chunk_b64"].as_str().unwrap_or("");
            let chunk = base64::engine::general_purpose::STANDARD
                .decode(chunk_b64)
                .map_err(|_| RpcError::new("MigrationSourceError", "invalid chunk base64"))?;
            let Some(stream) = state.transcript_streams.get_mut(&id) else {
                return Err(RpcError::new(
                    "MigrationSourceError",
                    "unknown stream handle",
                ));
            };
            match stream.feed(&chunk) {
                Ok(members) => Ok(Value::Array(members)),
                Err(e) => {
                    state.transcript_streams.remove(&id);
                    Err(e)
                }
            }
        }
        "migration.transcript.stream.finish" => {
            let id = payload["handle"].as_u64().unwrap_or(0);
            let Some(stream) = state.transcript_streams.remove(&id) else {
                return Err(RpcError::new(
                    "MigrationSourceError",
                    "unknown stream handle",
                ));
            };
            stream.finish()?;
            Ok(json!({"ok": true}))
        }
        "migration.transcript.stream.close" => {
            let id = payload["handle"].as_u64().unwrap_or(0);
            state.transcript_streams.remove(&id);
            Ok(json!({"ok": true}))
        }
        "migration.transcript.pager.open" => {
            let limits = payload.get("limits").unwrap_or(&Value::Null);
            let id = state.alloc_handle();
            state
                .transcript_pagers
                .insert(id, TranscriptPager::from_limits(limits));
            Ok(json!({"handle": id}))
        }
        "migration.transcript.pager.push" => {
            let id = payload["handle"].as_u64().unwrap_or(0);
            let member = payload.get("member").unwrap_or(&Value::Null);
            let Some(pager) = state.transcript_pagers.get_mut(&id) else {
                return Err(RpcError::new(
                    "MigrationSourceError",
                    "unknown pager handle",
                ));
            };
            match pager.push_member(member) {
                Ok(Some(page)) => Ok(page),
                Ok(None) => Ok(Value::Null),
                Err(e) => {
                    state.transcript_pagers.remove(&id);
                    Err(e)
                }
            }
        }
        "migration.transcript.pager.finish" => {
            let id = payload["handle"].as_u64().unwrap_or(0);
            let Some(mut pager) = state.transcript_pagers.remove(&id) else {
                return Err(RpcError::new(
                    "MigrationSourceError",
                    "unknown pager handle",
                ));
            };
            Ok(pager.finish()?.unwrap_or(Value::Null))
        }
        "migration.transcript.pager.close" => {
            let id = payload["handle"].as_u64().unwrap_or(0);
            state.transcript_pagers.remove(&id);
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::value(format!("unknown transcript op: {op}"))),
    }
}
