//! Strict bounded storage.v2 MessagePack framing; no semantic dispatch lives here.

use std::fmt;
use std::io::{self, IoSlice, Read, Write};

pub use crate::generated_storage_v2::{
    AUTH_TOKEN_BYTES, MAX_BLOB_CHUNK_BYTES, MAX_COMMAND_ID_BYTES, MAX_ERROR_CODE_BYTES,
    MAX_ERROR_MESSAGE_BYTES, MAX_FRAME_BODY_BYTES, MAX_OPERATION_BYTES, MAX_PAYLOAD_BYTES,
    MAX_SCHEMA_IDS, PROTOCOL_VERSION,
};
use crate::generated_storage_v2::{
    FIELD_AUTH_TOKEN, FIELD_CHUNK_INDEX, FIELD_COMMAND_ID, FIELD_CORRELATION_ID,
    FIELD_DEADLINE_UNIX_MS, FIELD_ERROR_CODE, FIELD_ERROR_MESSAGE, FIELD_FINAL, FIELD_KIND,
    FIELD_MAXIMUM_VERSION, FIELD_MINIMUM_VERSION, FIELD_OPERATION, FIELD_OWNER_ID, FIELD_PAYLOAD,
    FIELD_PROTOCOL_VERSION, FIELD_RETRYABLE, FIELD_SCHEMA_ID, FIELD_SCHEMA_IDS, FIELD_STATUS,
    FIELD_STREAM_ID, FIELD_TENANT_ID, FIELD_TOTAL_PAYLOAD_BYTES, KIND_BLOB_CHUNK, KIND_HELLO,
    KIND_REQUEST, KIND_RESPONSE, KIND_RESPONSE_CHUNK, MAX_DAEMON_AUTH_SECRET_BYTES,
    MIN_DAEMON_AUTH_SECRET_BYTES, REQUIRED_BLOB_CHUNK_FIELDS, REQUIRED_HELLO_FIELDS,
    REQUIRED_REQUEST_FIELDS, REQUIRED_RESPONSE_CHUNK_FIELDS, REQUIRED_RESPONSE_FIELDS,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

/// Canonical durable task-event payload format version (`contracts/tofudb_ir_v1.json`
/// `eventFormat.version`).
pub const EVENT_FORMAT_VERSION: u32 = 1;

/// Maximum byte length of a single turn projection `append_text` delta
/// (`contracts/tofudb_ir_v1.json` `logicalTables[turns].maximumTurnProjectionTextAppendBytes`).
pub const MAX_TURN_PROJECTION_TEXT_APPEND_BYTES: usize = 65536;

/// Maximum trimmed Unicode scalar value count accepted for a `storage.v2`
/// `hybrid_index.search` text query (`query` / `text`).
pub const HYBRID_INDEX_MAX_QUERY_CHARS: usize = 4096;

/// Normalizes a caller-supplied text query for `storage.v2` `hybrid_index.search`
/// by trimming surrounding whitespace and slicing cleanly to at most
/// [`HYBRID_INDEX_MAX_QUERY_CHARS`] Unicode scalar values on a valid UTF-8
/// boundary (trimming any trailing whitespace exposed by truncation).
pub fn normalize_hybrid_index_query(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.char_indices().nth(HYBRID_INDEX_MAX_QUERY_CHARS) {
        Some((byte_idx, _)) => trimmed[..byte_idx].trim_end(),
        None => trimmed,
    }
}

/// Catalog operations that are only implemented by the native TofuDB authority.
///
/// The unified context ledger (`docs/CONTEXT_COMPACTION.md`) now runs through
/// the shared `tofu-compaction::context_ledger` engine on both native TofuDB
/// and the SQL authority (SQLite + PostgreSQL), leaving zero native-only
/// operations in the catalog.
pub const NATIVE_ONLY_STORAGE_OPERATIONS: &[(&str, &str)] = &[];

pub fn native_only_storage_operation(name: &str) -> Option<&'static str> {
    NATIVE_ONLY_STORAGE_OPERATIONS
        .iter()
        .find(|(operation, _)| *operation == name)
        .map(|(_, owner)| *owner)
}

const AUTH_TOKEN_DOMAIN: &[u8] = b"tofu.storage.v2.auth-token\0";

pub fn derive_auth_token(secret: &[u8]) -> io::Result<[u8; 32]> {
    if !(MIN_DAEMON_AUTH_SECRET_BYTES..=MAX_DAEMON_AUTH_SECRET_BYTES).contains(&secret.len())
        || !secret.is_ascii()
    {
        return Err(invalid_input(
            "TOFU_STORAGE_TOKEN must contain 32..256 ASCII bytes",
        ));
    }
    let mut digest = Sha256::new();
    digest.update(AUTH_TOKEN_DOMAIN);
    digest.update(secret);
    Ok(digest.finalize().into())
}

#[derive(Clone, Eq, PartialEq)]
pub struct Hello {
    pub correlation_id: [u8; 16],
    pub minimum_version: u16,
    pub maximum_version: u16,
    pub schema_ids: Vec<u32>,
    pub auth_token: [u8; AUTH_TOKEN_BYTES],
}

impl fmt::Debug for Hello {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Hello")
            .field("correlation_id", &self.correlation_id)
            .field("minimum_version", &self.minimum_version)
            .field("maximum_version", &self.maximum_version)
            .field("schema_ids", &self.schema_ids)
            .field("auth_token", &"<redacted>")
            .finish()
    }
}

impl Drop for Hello {
    fn drop(&mut self) {
        self.auth_token.zeroize();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedProtocol {
    pub protocol_version: u16,
    pub schema_id: u32,
}

impl Hello {
    pub fn negotiate(&self, local_schema_ids: &[u32]) -> io::Result<NegotiatedProtocol> {
        Message::Hello(self.clone()).validate()?;
        if local_schema_ids.is_empty()
            || local_schema_ids.len() > MAX_SCHEMA_IDS
            || local_schema_ids.contains(&0)
            || !local_schema_ids.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(invalid_input("invalid local storage.v2 schema set"));
        }
        let schema_id = self
            .schema_ids
            .iter()
            .rev()
            .find(|schema| local_schema_ids.binary_search(schema).is_ok())
            .copied()
            .ok_or_else(|| invalid("storage.v2 has no mutually supported schema"))?;
        Ok(NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub correlation_id: [u8; 16],
    pub deadline_unix_ms: u64,
    pub owner_id: u64,
    pub tenant_id: Option<u64>,
    pub command_id: Option<String>,
    pub schema_id: u32,
    pub operation: String,
    pub payload: Vec<u8>,
}

/// Borrowed view of a [`Request`] for zero-copy wire framing without cloning `payload`,
/// `operation`, or `command_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestRef<'a> {
    pub correlation_id: [u8; 16],
    pub deadline_unix_ms: u64,
    pub owner_id: u64,
    pub tenant_id: Option<u64>,
    pub command_id: Option<&'a str>,
    pub schema_id: u32,
    pub operation: &'a str,
    pub payload: &'a [u8],
}

impl<'a> RequestRef<'a> {
    pub fn validate(&self) -> io::Result<()> {
        validate_identifier(&self.correlation_id, "correlation ID")?;
        validate_identity(self.owner_id, self.tenant_id, self.schema_id)?;
        if self.deadline_unix_ms == 0 || self.payload.len() > MAX_PAYLOAD_BYTES {
            return Err(invalid_input("invalid storage.v2 request bound"));
        }
        validate_text(self.operation, MAX_OPERATION_BYTES, "operation")?;
        if let Some(command_id) = self.command_id {
            validate_text(command_id, MAX_COMMAND_ID_BYTES, "command ID")?;
        }
        Ok(())
    }

    fn encode_header_into(&self, bytes: &mut impl FrameBodySink) {
        put_map(bytes, 10);
        put_field_uint(bytes, FIELD_KIND, KIND_REQUEST);
        put_field_uint(bytes, FIELD_PROTOCOL_VERSION, PROTOCOL_VERSION as u64);
        put_field_binary(bytes, FIELD_CORRELATION_ID, &self.correlation_id);
        put_field_uint(bytes, FIELD_DEADLINE_UNIX_MS, self.deadline_unix_ms);
        put_field_uint(bytes, FIELD_OWNER_ID, self.owner_id);
        put_uint(bytes, FIELD_TENANT_ID);
        put_optional_uint(bytes, self.tenant_id);
        put_uint(bytes, FIELD_COMMAND_ID);
        put_optional_string(bytes, self.command_id);
        put_field_uint(bytes, FIELD_SCHEMA_ID, self.schema_id as u64);
        put_field_string(bytes, FIELD_OPERATION, self.operation);
        put_uint(bytes, FIELD_PAYLOAD);
        put_binary_header(bytes, self.payload.len());
    }
}

impl Request {
    pub fn as_ref(&self) -> RequestRef<'_> {
        RequestRef {
            correlation_id: self.correlation_id,
            deadline_unix_ms: self.deadline_unix_ms,
            owner_id: self.owner_id,
            tenant_id: self.tenant_id,
            command_id: self.command_id.as_deref(),
            schema_id: self.schema_id,
            operation: &self.operation,
            payload: &self.payload,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        self.as_ref().validate()
    }

    pub fn remaining_at(&self, now_unix_ms: u64) -> io::Result<std::time::Duration> {
        self.deadline_unix_ms
            .checked_sub(now_unix_ms)
            .filter(|remaining| *remaining > 0)
            .map(std::time::Duration::from_millis)
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "storage.v2 deadline elapsed"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub correlation_id: [u8; 16],
    pub schema_id: u32,
    pub payload: Vec<u8>,
    pub status: u16,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub retryable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlobChunk {
    pub correlation_id: [u8; 16],
    pub deadline_unix_ms: u64,
    pub owner_id: u64,
    pub tenant_id: Option<u64>,
    pub command_id: Option<String>,
    pub schema_id: u32,
    pub payload: Vec<u8>,
    pub stream_id: [u8; 16],
    pub chunk_index: u32,
    pub final_chunk: bool,
    pub total_payload_bytes: u64,
}

/// Borrowed view of a [`BlobChunk`] for zero-copy vectored framing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlobChunkRef<'a> {
    pub correlation_id: [u8; 16],
    pub deadline_unix_ms: u64,
    pub owner_id: u64,
    pub tenant_id: Option<u64>,
    pub command_id: Option<&'a str>,
    pub schema_id: u32,
    pub payload: &'a [u8],
    pub stream_id: [u8; 16],
    pub chunk_index: u32,
    pub final_chunk: bool,
    pub total_payload_bytes: u64,
}

impl<'a> BlobChunkRef<'a> {
    pub fn validate(&self) -> io::Result<()> {
        validate_identifier(&self.correlation_id, "correlation ID")?;
        validate_identifier(&self.stream_id, "stream ID")?;
        validate_identity(self.owner_id, self.tenant_id, self.schema_id)?;
        if self.deadline_unix_ms == 0
            || self.payload.is_empty()
            || self.payload.len() > MAX_BLOB_CHUNK_BYTES
            || self.total_payload_bytes == 0
            || self.payload.len() as u64 > self.total_payload_bytes
        {
            return Err(invalid_input("invalid storage.v2 blob chunk bound"));
        }
        if let Some(command_id) = self.command_id {
            validate_text(command_id, MAX_COMMAND_ID_BYTES, "command ID")?;
        }
        Ok(())
    }

    fn encode_pre_payload(&self, bytes: &mut impl FrameBodySink) {
        put_map(bytes, 13);
        put_field_uint(bytes, FIELD_KIND, KIND_BLOB_CHUNK);
        put_field_uint(bytes, FIELD_PROTOCOL_VERSION, PROTOCOL_VERSION as u64);
        put_field_binary(bytes, FIELD_CORRELATION_ID, &self.correlation_id);
        put_field_uint(bytes, FIELD_DEADLINE_UNIX_MS, self.deadline_unix_ms);
        put_field_uint(bytes, FIELD_OWNER_ID, self.owner_id);
        put_uint(bytes, FIELD_TENANT_ID);
        put_optional_uint(bytes, self.tenant_id);
        put_uint(bytes, FIELD_COMMAND_ID);
        put_optional_string(bytes, self.command_id);
        put_field_uint(bytes, FIELD_SCHEMA_ID, self.schema_id as u64);
        put_uint(bytes, FIELD_PAYLOAD);
        put_binary_header(bytes, self.payload.len());
    }

    fn encode_post_payload(&self, bytes: &mut impl FrameBodySink) {
        put_field_binary(bytes, FIELD_STREAM_ID, &self.stream_id);
        put_field_uint(bytes, FIELD_CHUNK_INDEX, self.chunk_index as u64);
        put_uint(bytes, FIELD_FINAL);
        put_bool(bytes, self.final_chunk);
        put_field_uint(bytes, FIELD_TOTAL_PAYLOAD_BYTES, self.total_payload_bytes);
    }
}

impl BlobChunk {
    fn as_ref(&self) -> BlobChunkRef<'_> {
        BlobChunkRef {
            correlation_id: self.correlation_id,
            deadline_unix_ms: self.deadline_unix_ms,
            owner_id: self.owner_id,
            tenant_id: self.tenant_id,
            command_id: self.command_id.as_deref(),
            schema_id: self.schema_id,
            payload: &self.payload,
            stream_id: self.stream_id,
            chunk_index: self.chunk_index,
            final_chunk: self.final_chunk,
            total_payload_bytes: self.total_payload_bytes,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponseChunk {
    pub correlation_id: [u8; 16],
    pub schema_id: u32,
    pub payload: Vec<u8>,
    pub stream_id: [u8; 16],
    pub chunk_index: u32,
    pub final_chunk: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Message {
    Hello(Hello),
    Request(Request),
    Response(Response),
    BlobChunk(BlobChunk),
    ResponseChunk(ResponseChunk),
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn validate_text(value: &str, maximum: usize, name: &str) -> io::Result<()> {
    if value.is_empty() || value.len() > maximum || value.as_bytes().contains(&0) {
        return Err(invalid_input(format!("invalid storage.v2 {name}")));
    }
    Ok(())
}

fn validate_identity(owner_id: u64, tenant_id: Option<u64>, schema_id: u32) -> io::Result<()> {
    if owner_id == 0 || tenant_id == Some(0) || schema_id == 0 {
        return Err(invalid_input(
            "storage.v2 owner, tenant, and schema IDs must be positive",
        ));
    }
    Ok(())
}

fn validate_identifier(identifier: &[u8; 16], name: &str) -> io::Result<()> {
    if identifier.iter().all(|byte| *byte == 0) {
        return Err(invalid_input(format!("storage.v2 {name} may not be zero")));
    }
    Ok(())
}

impl Message {
    fn validate(&self) -> io::Result<()> {
        match self {
            Self::Hello(message) => {
                validate_identifier(&message.correlation_id, "correlation ID")?;
                if message.minimum_version == 0
                    || message.minimum_version > PROTOCOL_VERSION
                    || message.maximum_version < PROTOCOL_VERSION
                    || message.minimum_version > message.maximum_version
                    || message.schema_ids.is_empty()
                    || message.schema_ids.len() > MAX_SCHEMA_IDS
                    || message.schema_ids.contains(&0)
                    || !message.schema_ids.windows(2).all(|pair| pair[0] < pair[1])
                    || message.auth_token.iter().all(|byte| *byte == 0)
                {
                    return Err(invalid_input("invalid storage.v2 hello negotiation"));
                }
            }
            Self::Request(message) => {
                message.validate()?;
            }
            Self::Response(message) => {
                validate_identifier(&message.correlation_id, "correlation ID")?;
                if message.schema_id == 0 || message.payload.len() > MAX_PAYLOAD_BYTES {
                    return Err(invalid_input("invalid storage.v2 response bound"));
                }
                match (
                    message.status,
                    message.error_code.as_deref(),
                    message.error_message.as_deref(),
                ) {
                    (0, None, None) if !message.retryable => {}
                    (0, _, _) => {
                        return Err(invalid_input("successful response carries error fields"));
                    }
                    (_, Some(error_code), Some(error_message)) if message.payload.is_empty() => {
                        validate_text(error_code, MAX_ERROR_CODE_BYTES, "error code")?;
                        validate_text(error_message, MAX_ERROR_MESSAGE_BYTES, "error message")?;
                    }
                    _ => return Err(invalid_input("invalid failed response envelope")),
                }
            }
            Self::BlobChunk(message) => {
                message.as_ref().validate()?;
            }
            Self::ResponseChunk(message) => {
                validate_identifier(&message.correlation_id, "correlation ID")?;
                validate_identifier(&message.stream_id, "stream ID")?;
                if message.schema_id == 0
                    || message.payload.is_empty()
                    || message.payload.len() > MAX_BLOB_CHUNK_BYTES
                {
                    return Err(invalid_input("invalid storage.v2 response chunk bound"));
                }
            }
        }
        Ok(())
    }

    /// Count with the same encoding operations; no frame buffer is allocated.
    fn encoded_body_length(&self) -> io::Result<usize> {
        self.validate()?;
        let mut counter = FrameBodyLength::default();
        self.encode_validated_into(&mut counter);
        if counter.0 > MAX_FRAME_BODY_BYTES {
            return Err(invalid_input("storage.v2 frame body exceeds 8 MiB"));
        }
        Ok(counter.0)
    }

    fn encode_validated_into(&self, bytes: &mut impl FrameBodySink) {
        match self {
            Self::Hello(message) => {
                put_map(bytes, 6);
                put_field_uint(bytes, FIELD_KIND, KIND_HELLO);
                put_field_binary(bytes, FIELD_CORRELATION_ID, &message.correlation_id);
                put_field_uint(bytes, FIELD_MINIMUM_VERSION, message.minimum_version as u64);
                put_field_uint(bytes, FIELD_MAXIMUM_VERSION, message.maximum_version as u64);
                put_uint(bytes, FIELD_SCHEMA_IDS);
                put_array(bytes, message.schema_ids.len());
                for schema in &message.schema_ids {
                    put_uint(bytes, *schema as u64);
                }
                put_field_binary(bytes, FIELD_AUTH_TOKEN, &message.auth_token);
            }
            Self::Request(message) => {
                let req = message.as_ref();
                req.encode_header_into(bytes);
                bytes.extend_from_slice(req.payload);
            }
            Self::Response(message) => {
                put_map(bytes, 9);
                put_field_uint(bytes, FIELD_KIND, KIND_RESPONSE);
                put_field_uint(bytes, FIELD_PROTOCOL_VERSION, PROTOCOL_VERSION as u64);
                put_field_binary(bytes, FIELD_CORRELATION_ID, &message.correlation_id);
                put_field_uint(bytes, FIELD_SCHEMA_ID, message.schema_id as u64);
                put_field_binary(bytes, FIELD_PAYLOAD, &message.payload);
                put_field_uint(bytes, FIELD_STATUS, message.status as u64);
                put_uint(bytes, FIELD_ERROR_CODE);
                put_optional_string(bytes, message.error_code.as_deref());
                put_uint(bytes, FIELD_ERROR_MESSAGE);
                put_optional_string(bytes, message.error_message.as_deref());
                put_uint(bytes, FIELD_RETRYABLE);
                put_bool(bytes, message.retryable);
            }
            Self::BlobChunk(message) => {
                let chunk = message.as_ref();
                chunk.encode_pre_payload(bytes);
                bytes.extend_from_slice(chunk.payload);
                chunk.encode_post_payload(bytes);
            }
            Self::ResponseChunk(message) => {
                put_map(bytes, 8);
                put_field_uint(bytes, FIELD_KIND, KIND_RESPONSE_CHUNK);
                put_field_uint(bytes, FIELD_PROTOCOL_VERSION, PROTOCOL_VERSION as u64);
                put_field_binary(bytes, FIELD_CORRELATION_ID, &message.correlation_id);
                put_field_uint(bytes, FIELD_SCHEMA_ID, message.schema_id as u64);
                put_field_binary(bytes, FIELD_PAYLOAD, &message.payload);
                put_field_binary(bytes, FIELD_STREAM_ID, &message.stream_id);
                put_field_uint(bytes, FIELD_CHUNK_INDEX, message.chunk_index as u64);
                put_uint(bytes, FIELD_FINAL);
                put_bool(bytes, message.final_chunk);
            }
        }
    }

    fn encode_known_length(&self, length: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(length);
        self.encode_validated_into(&mut bytes);
        debug_assert_eq!(bytes.len(), length);
        bytes
    }

    pub fn encode_body(&self) -> io::Result<Vec<u8>> {
        Ok(self.encode_known_length(self.encoded_body_length()?))
    }

    pub fn decode_body(bytes: &[u8]) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_FRAME_BODY_BYTES {
            return Err(invalid("storage.v2 frame body size is invalid"));
        }
        let mut decoder = Decoder::new(bytes);
        let fields = decoder.fields()?;
        if !decoder.is_finished() {
            return Err(invalid("storage.v2 frame has trailing bytes"));
        }
        let message = fields.into_message()?;
        message
            .validate()
            .map_err(|error| invalid(error.to_string()))?;
        Ok(message)
    }
}

/// Frame-body drop hygiene, classified by content. The authentication
/// handshake and every operation that can carry bearer material, provider
/// keys, redeem codes, or migration state keep their transient body buffer
/// zeroed on drop. All other frames carry user content whose privacy comes
/// from process isolation (the kernel zeroes pages on handout; freed heap
/// is unreachable to other processes), so zeroing them bought no meaningful
/// mitigation at a measurable hot-path cost (~8.5% of connection CPU on
/// large turns). Decoded payloads are owned by the `Message` and were never
/// zeroized on either policy; this classification changes only the
/// transient frame buffer. The set is deliberately conservative: when in
/// doubt, an operation is secret-class.
pub fn is_secret_class_operation(operation: &str) -> bool {
    operation.starts_with("credential.")
        || operation.starts_with("provider.")
        || operation.starts_with("oauth.")
        || operation.starts_with("auth.")
        || operation.starts_with("api_key.")
        || operation.starts_with("billing.")
        || operation.starts_with("migration.")
        || operation.starts_with("model_routing_secret.")
        || operation.starts_with("channel.")
        || operation.starts_with("desktop_pairing.")
        || matches!(
            operation,
            "tenant.user.authentication" | "tenant.user.create" | "tenant.user.patch"
        )
}

impl Message {
    /// Whether the transient body buffer of this frame must be zeroed on
    /// drop. Responses are content-class by contract: secret-bearing
    /// operations redact or envelope their results (e.g. `provider.list`
    /// returns ciphertext envelopes), and the handshake acknowledgement
    /// carries no token.
    fn body_is_secret_class(&self) -> bool {
        match self {
            Message::Hello(_) => true,
            Message::Request(request) => is_secret_class_operation(&request.operation),
            Message::Response(_) | Message::BlobChunk(_) | Message::ResponseChunk(_) => false,
        }
    }
}

/// A representation choice with exact ownership retained through frame I/O.
pub struct FrameBufferPlan<G> {
    pub guard: G,
    pub spilled: bool,
}

impl<G> FrameBufferPlan<G> {
    pub fn memory(guard: G) -> Self {
        Self {
            guard,
            spilled: false,
        }
    }
}

struct ScratchFrameFile {
    file: std::fs::File,
    secret_class: bool,
}
impl ScratchFrameFile {
    fn new(secret_class: bool) -> io::Result<Self> {
        Ok(Self {
            file: tempfile::tempfile()?,
            secret_class,
        })
    }
}
impl Drop for ScratchFrameFile {
    fn drop(&mut self) {
        if !self.secret_class {
            return;
        }
        // Best effort even on incomplete reads/encodes or failed mapping.
        // This private scratch state never enters durable authority storage.
        use std::io::{Seek, SeekFrom};
        if let Ok(metadata) = self.file.metadata() {
            if self.file.seek(SeekFrom::Start(0)).is_ok() {
                let zeros = [0u8; 8192];
                let mut remaining = metadata.len();
                while remaining > 0 {
                    let count = remaining.min(zeros.len() as u64) as usize;
                    if self.file.write_all(&zeros[..count]).is_err() {
                        break;
                    }
                    remaining -= count as u64;
                }
                let _ = self.file.flush();
            }
        }
    }
}

enum FrameBodyBytes {
    Memory(Vec<u8>),
    File {
        mapping: memmap2::MmapMut,
        _file: ScratchFrameFile,
    },
}

impl FrameBodyBytes {
    #[cfg(test)]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::File { mapping, .. } => mapping,
        }
    }
}

struct FrameBody {
    bytes: FrameBodyBytes,
    secret_class: bool,
}

impl FrameBody {
    fn new(bytes: Vec<u8>, secret_class: bool) -> Self {
        Self {
            bytes: FrameBodyBytes::Memory(bytes),
            secret_class,
        }
    }

    fn from_file(file: ScratchFrameFile, secret_class: bool) -> io::Result<Self> {
        // SAFETY: this is an exclusively owned, private anonymous temporary
        // file. It has been fully written, is never cloned/exposed/truncated,
        // and outlives its mapping. Only this body can mutate mapped bytes.
        #[allow(unsafe_code)]
        let mapping = unsafe { memmap2::MmapOptions::new().map_mut(&file.file)? };
        Ok(Self {
            bytes: FrameBodyBytes::File {
                mapping,
                _file: file,
            },
            secret_class,
        })
    }
    fn set_secret_class(&mut self, secret_class: bool) {
        self.secret_class = secret_class;
        if let FrameBodyBytes::File { _file, .. } = &mut self.bytes {
            _file.secret_class = secret_class;
        }
    }
}

impl std::ops::Deref for FrameBody {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &self.bytes {
            FrameBodyBytes::Memory(bytes) => bytes,
            FrameBodyBytes::File { mapping, .. } => mapping,
        }
    }
}

impl Drop for FrameBody {
    fn drop(&mut self) {
        if self.secret_class {
            match &mut self.bytes {
                FrameBodyBytes::Memory(bytes) => bytes.zeroize(),
                FrameBodyBytes::File { mapping, .. } => mapping[..].zeroize(),
            }
        }
    }
}

struct FileFrameSink<'a> {
    writer: Option<std::io::BufWriter<&'a mut std::fs::File>>,
    error: Option<io::Error>,
}
impl Drop for FileFrameSink<'_> {
    fn drop(&mut self) {
        // into_parts never flushes: preserve the original error and clear the
        // private encoding copy even after a partial write or writer panic.
        if let Some(writer) = self.writer.take() {
            let (_, buffer) = writer.into_parts();
            let mut buffer = buffer.unwrap_or_else(|panic| panic.into_inner());
            buffer.zeroize();
        }
    }
}
impl FrameBodySink for FileFrameSink<'_> {
    fn push(&mut self, byte: u8) {
        self.extend_from_slice(&[byte]);
    }
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.error.is_none() {
            if let Some(writer) = self.writer.as_mut() {
                if let Err(error) = writer.write_all(bytes) {
                    self.error = Some(error);
                }
            }
        }
    }
}

fn write_all_vectored(writer: &mut impl Write, parts: [&[u8]; 3]) -> io::Result<usize> {
    let total: usize = parts.iter().map(|part| part.len()).sum();
    let mut first = 0;
    let mut offset = 0;
    let mut sent = 0;
    while first < parts.len() {
        while first < parts.len() && offset == parts[first].len() {
            first += 1;
            offset = 0;
        }
        if first == parts.len() {
            break;
        }
        let mut buffers = [IoSlice::new(&[]), IoSlice::new(&[]), IoSlice::new(&[])];
        let mut count = 0;
        for (index, part) in parts.iter().enumerate().skip(first) {
            let slice = if index == first {
                &part[offset..]
            } else {
                part
            };
            if !slice.is_empty() {
                buffers[count] = IoSlice::new(slice);
                count += 1;
            }
        }
        let mut written = match writer.write_vectored(&buffers[..count]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "storage.v2 frame write made no progress",
                ))
            }
            Ok(written) if written <= total - sent => written,
            Ok(_) => return Err(invalid("storage.v2 frame write overran")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        sent += written;
        while written > 0 {
            let remaining = parts[first].len() - offset;
            if written < remaining {
                offset += written;
                break;
            }
            written -= remaining;
            first += 1;
            offset = 0;
        }
    }
    Ok(total)
}

struct ScratchZeroizeGuard<'a> {
    scratch: &'a mut Vec<u8>,
    secret_class: bool,
}

impl Drop for ScratchZeroizeGuard<'_> {
    fn drop(&mut self) {
        if self.secret_class {
            self.scratch.zeroize();
        }
    }
}

/// Write a [`RequestRef`] frame directly to `writer` without copying `request.payload`.
///
/// Uses `scratch` exclusively for the fixed-bound frame prefix and MessagePack header
/// (never the variable-length payload), computes a streaming CRC32C across header and
/// payload, and submits `[prefix+header, payload, checksum]` in a single vectored write.
pub fn write_request_frame(
    writer: &mut impl Write,
    request: &RequestRef<'_>,
    scratch: &mut Vec<u8>,
) -> io::Result<usize> {
    request.validate()?;
    let guard = ScratchZeroizeGuard {
        scratch,
        secret_class: is_secret_class_operation(request.operation),
    };
    guard.scratch.clear();
    guard.scratch.extend_from_slice(&[0_u8; 4]);
    request.encode_header_into(guard.scratch);
    let header_len = guard.scratch.len() - 4;
    let body_length = header_len
        .checked_add(request.payload.len())
        .ok_or_else(|| invalid_input("storage.v2 frame body exceeds 8 MiB"))?;
    if body_length > MAX_FRAME_BODY_BYTES {
        return Err(invalid_input("storage.v2 frame body exceeds 8 MiB"));
    }
    let length = u32::try_from(body_length).map_err(|_| invalid_input("frame length overflow"))?;
    guard.scratch[..4].copy_from_slice(&length.to_be_bytes());
    let crc = crc32c::crc32c_append(crc32c::crc32c(&guard.scratch[4..]), request.payload);
    let checksum = crc.to_be_bytes();
    write_all_vectored(
        writer,
        [guard.scratch.as_slice(), request.payload, &checksum],
    )
}

/// Write a [`BlobChunkRef`] frame directly to `writer` without copying `chunk.payload`.
///
/// Uses `scratch` exclusively for the bounded pre-payload header, post-payload trailer,
/// and checksum, submitting `[prefix+pre_header, payload, post_trailer+checksum]` in one
/// vectored write.
pub fn write_blob_chunk_frame(
    writer: &mut impl Write,
    chunk: &BlobChunkRef<'_>,
    scratch: &mut Vec<u8>,
) -> io::Result<usize> {
    chunk.validate()?;
    scratch.clear();
    scratch.extend_from_slice(&[0_u8; 4]);
    chunk.encode_pre_payload(scratch);
    let pre_end = scratch.len();
    chunk.encode_post_payload(scratch);
    let post_end = scratch.len();
    let body_length = (pre_end - 4)
        .checked_add(chunk.payload.len())
        .and_then(|len| len.checked_add(post_end - pre_end))
        .ok_or_else(|| invalid_input("storage.v2 frame body exceeds 8 MiB"))?;
    if body_length > MAX_FRAME_BODY_BYTES {
        return Err(invalid_input("storage.v2 frame body exceeds 8 MiB"));
    }
    let length = u32::try_from(body_length).map_err(|_| invalid_input("frame length overflow"))?;
    scratch[..4].copy_from_slice(&length.to_be_bytes());
    let crc = crc32c::crc32c(&scratch[4..pre_end]);
    let crc = crc32c::crc32c_append(crc, chunk.payload);
    let crc = crc32c::crc32c_append(crc, &scratch[pre_end..post_end]);
    scratch.extend_from_slice(&crc.to_be_bytes());
    write_all_vectored(
        writer,
        [&scratch[..pre_end], chunk.payload, &scratch[pre_end..]],
    )
}

/// Append a complete framed [`RequestRef`] (`length || body || crc32c`) directly into `out`,
/// avoiding intermediate `Request` and frame-body allocations when pipelining multiple reads.
pub fn encode_request_frame_into(out: &mut Vec<u8>, request: &RequestRef<'_>) -> io::Result<usize> {
    request.validate()?;
    // Count with the wire encoder before mutating a pipeline. Reserve the CRC
    // too, so appending it cannot reallocate an entire payload-sized buffer.
    let mut body = FrameBodyLength::default();
    request.encode_header_into(&mut body);
    body.extend_from_slice(request.payload);
    if body.0 > MAX_FRAME_BODY_BYTES {
        return Err(invalid_input("storage.v2 frame body exceeds 8 MiB"));
    }
    let length = u32::try_from(body.0).map_err(|_| invalid_input("frame length overflow"))?;
    let frame_len = 8 + body.0;
    out.reserve(frame_len);
    out.extend_from_slice(&length.to_be_bytes());
    let body_start = out.len();
    request.encode_header_into(out);
    out.extend_from_slice(request.payload);
    let checksum = crc32c::crc32c(&out[body_start..]).to_be_bytes();
    out.extend_from_slice(&checksum);
    Ok(frame_len)
}

pub fn write_frame(writer: &mut impl Write, message: &Message) -> io::Result<usize> {
    write_frame_with_admission(writer, message, |_| Ok(()))
}

pub fn write_frame_with_admission<G>(
    writer: &mut impl Write,
    message: &Message,
    admit: impl FnOnce(usize) -> io::Result<G>,
) -> io::Result<usize> {
    write_frame_with_buffer_plan(writer, message, |bytes| {
        admit(bytes).map(FrameBufferPlan::memory)
    })
}

pub fn write_frame_with_buffer_plan<G>(
    writer: &mut impl Write,
    message: &Message,
    admit: impl FnOnce(usize) -> io::Result<FrameBufferPlan<G>>,
) -> io::Result<usize> {
    // Count before allocation, using the encoding itself, then retain admission
    // through checksum/encoding and every short or interrupted write.
    let body_length = message.encoded_body_length()?;
    let plan = admit(body_length)?;
    let body = if plan.spilled {
        let mut file = ScratchFrameFile::new(message.body_is_secret_class())?;
        {
            let mut sink = FileFrameSink {
                writer: Some(std::io::BufWriter::new(&mut file.file)),
                error: None,
            };
            message.encode_validated_into(&mut sink);
            if let Some(error) = sink.error.take() {
                return Err(error);
            }
            if let Some(writer) = sink.writer.as_mut() {
                writer.flush()?;
            }
        }
        FrameBody::from_file(file, message.body_is_secret_class())?
    } else {
        FrameBody::new(
            message.encode_known_length(body_length),
            message.body_is_secret_class(),
        )
    };
    let length = u32::try_from(body.len()).map_err(|_| invalid_input("frame length overflow"))?;
    let prefix = length.to_be_bytes();
    let checksum = crc32c::crc32c(&body).to_be_bytes();
    // Submit the complete frame together on vectored transports. Separate
    // tiny writes can strand a healthy peer behind Nagle/delayed ACK until
    // its unchanged mid-frame deadline. Generic writers may still write one
    // slice at a time; short writes advance across all three exact boundaries.
    write_all_vectored(writer, [&prefix, &body, &checksum])
}

pub fn read_frame(reader: &mut impl Read) -> io::Result<Message> {
    read_frame_with_admission(reader, |_| Ok(()))
}

pub fn read_frame_with_admission<G>(
    reader: &mut impl Read,
    admit: impl FnOnce(usize) -> io::Result<G>,
) -> io::Result<Message> {
    read_frame_or_eof_with_admission(reader, admit)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "storage.v2 connection closed before a frame",
        )
    })
}

pub fn read_frame_or_eof_with_admission<G>(
    reader: &mut impl Read,
    admit: impl FnOnce(usize) -> io::Result<G>,
) -> io::Result<Option<Message>> {
    read_frame_or_eof_with_buffer_plan(reader, |bytes| admit(bytes).map(FrameBufferPlan::memory))
}

pub fn read_frame_or_eof_with_buffer_plan<G>(
    reader: &mut impl Read,
    admit: impl FnOnce(usize) -> io::Result<FrameBufferPlan<G>>,
) -> io::Result<Option<Message>> {
    let mut length_bytes = [0_u8; 4];
    let prefix_width = length_bytes.len();
    let prefix_read = loop {
        match reader.read(&mut length_bytes[..prefix_width]) {
            Ok(0) => return Ok(None),
            Ok(read) if read <= prefix_width => break read,
            // A nonconforming Read is a framing failure, never a panic.
            Ok(_) => return Err(invalid("storage.v2 frame read overran")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    };
    Ok(Some(read_frame_after_length_prefix(
        reader,
        length_bytes,
        prefix_read,
        admit,
    )?))
}

/// One framed-read outcome that separates a lapsed wait for the first byte
/// of a new frame from transport and framing failures.
///
/// Between frames a socket read timeout marks an *idle* peer, not a wedged
/// one: no byte of the next frame was consumed, so the parser is still
/// synchronized and the connection loop may re-arm the wait instead of
/// killing a healthy pooled session. A stall once the first byte arrived is
/// still an ordinary I/O error out of [`read_frame_after_length_prefix`].
#[derive(Debug)]
pub enum FrameRead {
    Message(Message),
    Eof,
    IdleLapsed,
}

#[cfg(test)]
fn read_frame_or_idle_with_admission<G>(
    reader: &mut impl Read,
    admit: impl FnOnce(usize) -> io::Result<G>,
) -> io::Result<FrameRead> {
    read_frame_or_idle_with_buffer_plan(reader, |bytes| admit(bytes).map(FrameBufferPlan::memory))
}

pub fn read_frame_or_idle_with_buffer_plan<G>(
    reader: &mut impl Read,
    admit: impl FnOnce(usize) -> io::Result<FrameBufferPlan<G>>,
) -> io::Result<FrameRead> {
    let mut length_bytes = [0_u8; 4];
    let prefix_width = length_bytes.len();
    let prefix_read = loop {
        match reader.read(&mut length_bytes[..prefix_width]) {
            Ok(0) => return Ok(FrameRead::Eof),
            Ok(read) if read <= prefix_width => break read,
            // A nonconforming Read is a framing failure, never a panic.
            Ok(_) => return Err(invalid("storage.v2 frame read overran")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(FrameRead::IdleLapsed)
            }
            Err(error) => return Err(error),
        }
    };
    Ok(FrameRead::Message(read_frame_after_length_prefix(
        reader,
        length_bytes,
        prefix_read,
        admit,
    )?))
}

fn read_frame_after_length_prefix<G>(
    reader: &mut impl Read,
    mut length_bytes: [u8; 4],
    prefix_read: usize,
    admit: impl FnOnce(usize) -> io::Result<FrameBufferPlan<G>>,
) -> io::Result<Message> {
    reader.read_exact(&mut length_bytes[prefix_read..])?;
    let length = u32::from_be_bytes(length_bytes) as usize;
    if length == 0 || length > MAX_FRAME_BODY_BYTES {
        return Err(invalid("storage.v2 declared frame length is invalid"));
    }
    // Rejecting the prefix happens before admission and allocation. The guard
    // covers body allocation, checksum validation, and MessagePack decoding.
    let plan = admit(length)?;
    // Fill the body straight from the socket: pre-zeroing the buffer only to
    // overwrite it was a top-5 memset on large frames. read_to_end writes
    // into spare capacity without initializing it; the truncation check is
    // the exact read_exact contract.
    // Four fixed trailer bytes move from stack storage to this frame's vector.
    // The admitted body bound is unchanged; no following frame is prefetched.
    let (mut body, checksum_bytes) = if plan.spilled {
        let mut file = ScratchFrameFile::new(true)?;
        let copied = io::copy(&mut (&mut *reader).take(length as u64), &mut file.file)?;
        if copied != length as u64 {
            return Err(invalid("truncated storage.v2 frame"));
        }
        let mut checksum = [0; 4];
        reader.read_exact(&mut checksum)?;
        (FrameBody::from_file(file, true)?, checksum)
    } else {
        let total = length + 4;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(total)
            .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
        let read = (&mut *reader).take(total as u64).read_to_end(&mut bytes)?;
        if read < length {
            return Err(invalid("truncated storage.v2 frame"));
        }
        if read < total {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        let checksum: [u8; 4] = bytes[length..]
            .try_into()
            .map_err(|_| invalid("invalid storage.v2 frame trailer"))?;
        bytes.truncate(length);
        (FrameBody::new(bytes, true), checksum)
    };
    if u32::from_be_bytes(checksum_bytes) != crc32c::crc32c(&body) {
        return Err(invalid("storage.v2 frame CRC32C mismatch"));
    }
    let message = Message::decode_body(&body)?;
    body.set_secret_class(message.body_is_secret_class());
    Ok(message)
}

// One encoding source of truth: real bytes and admission size use these operations.
trait FrameBodySink {
    fn push(&mut self, byte: u8);
    fn extend_from_slice(&mut self, bytes: &[u8]);
}
impl FrameBodySink for Vec<u8> {
    fn push(&mut self, byte: u8) {
        Vec::push(self, byte);
    }
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        Vec::extend_from_slice(self, bytes);
    }
}
#[derive(Default)]
struct FrameBodyLength(usize);
impl FrameBodySink for FrameBodyLength {
    fn push(&mut self, _: u8) {
        self.0 = self.0.saturating_add(1);
    }
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.0 = self.0.saturating_add(bytes.len());
    }
}

fn put_map(bytes: &mut impl FrameBodySink, length: usize) {
    if length <= 15 {
        bytes.push(0x80 | length as u8);
    } else if length <= u16::MAX as usize {
        bytes.push(0xde);
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        bytes.push(0xdf);
        bytes.extend_from_slice(&(length as u32).to_be_bytes());
    }
}

fn put_array(bytes: &mut impl FrameBodySink, length: usize) {
    if length <= 15 {
        bytes.push(0x90 | length as u8);
    } else {
        bytes.push(0xdc);
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
    }
}

fn put_uint(bytes: &mut impl FrameBodySink, value: u64) {
    match value {
        0..=0x7f => bytes.push(value as u8),
        0x80..=0xff => bytes.extend_from_slice(&[0xcc, value as u8]),
        0x100..=0xffff => {
            bytes.push(0xcd);
            bytes.extend_from_slice(&(value as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            bytes.push(0xce);
            bytes.extend_from_slice(&(value as u32).to_be_bytes());
        }
        _ => {
            bytes.push(0xcf);
            bytes.extend_from_slice(&value.to_be_bytes());
        }
    }
}

fn put_binary_header(bytes: &mut impl FrameBodySink, length: usize) {
    if length <= u8::MAX as usize {
        bytes.extend_from_slice(&[0xc4, length as u8]);
    } else if length <= u16::MAX as usize {
        bytes.push(0xc5);
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        bytes.push(0xc6);
        bytes.extend_from_slice(&(length as u32).to_be_bytes());
    }
}

fn put_binary(bytes: &mut impl FrameBodySink, value: &[u8]) {
    put_binary_header(bytes, value.len());
    bytes.extend_from_slice(value);
}

fn put_string(bytes: &mut impl FrameBodySink, value: &str) {
    let length = value.len();
    if length <= 31 {
        bytes.push(0xa0 | length as u8);
    } else if length <= u8::MAX as usize {
        bytes.extend_from_slice(&[0xd9, length as u8]);
    } else if length <= u16::MAX as usize {
        bytes.push(0xda);
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        bytes.push(0xdb);
        bytes.extend_from_slice(&(length as u32).to_be_bytes());
    }
    bytes.extend_from_slice(value.as_bytes());
}

fn put_bool(bytes: &mut impl FrameBodySink, value: bool) {
    bytes.push(if value { 0xc3 } else { 0xc2 });
}

fn put_optional_uint(bytes: &mut impl FrameBodySink, value: Option<u64>) {
    match value {
        Some(value) => put_uint(bytes, value),
        None => bytes.push(0xc0),
    }
}

fn put_optional_string(bytes: &mut impl FrameBodySink, value: Option<&str>) {
    match value {
        Some(value) => put_string(bytes, value),
        None => bytes.push(0xc0),
    }
}

fn put_field_uint(bytes: &mut impl FrameBodySink, field: u64, value: u64) {
    put_uint(bytes, field);
    put_uint(bytes, value);
}

fn put_field_binary(bytes: &mut impl FrameBodySink, field: u64, value: &[u8]) {
    put_uint(bytes, field);
    put_binary(bytes, value);
}

fn put_field_string(bytes: &mut impl FrameBodySink, field: u64, value: &str) {
    put_uint(bytes, field);
    put_string(bytes, value);
}

const _: () = assert!(FIELD_TOTAL_PAYLOAD_BYTES < 64);

#[derive(Default)]
struct Fields {
    seen: u64,
    kind: Option<u64>,
    version: Option<u64>,
    correlation: Option<Vec<u8>>,
    deadline: Option<u64>,
    owner: Option<u64>,
    tenant: Option<Option<u64>>,
    command: Option<Option<String>>,
    schema: Option<u64>,
    operation: Option<String>,
    payload: Option<Vec<u8>>,
    status: Option<u64>,
    error_code: Option<Option<String>>,
    error_message: Option<Option<String>>,
    retryable: Option<bool>,
    stream: Option<Vec<u8>>,
    chunk: Option<u64>,
    final_chunk: Option<bool>,
    total_payload_bytes: Option<u64>,
    minimum_version: Option<u64>,
    maximum_version: Option<u64>,
    schema_ids: Option<Vec<u32>>,
    auth_token: Option<Vec<u8>>,
}

impl Drop for Fields {
    fn drop(&mut self) {
        if let Some(auth_token) = &mut self.auth_token {
            auth_token.zeroize();
        }
    }
}

impl Fields {
    fn exact(&self, expected: &[u8]) -> io::Result<()> {
        let mask = expected
            .iter()
            .fold(0_u64, |mask, field| mask | (1_u64 << field));
        if self.seen != mask {
            return Err(invalid("storage.v2 message field set mismatch"));
        }
        Ok(())
    }

    fn correlation(&mut self) -> io::Result<[u8; 16]> {
        let value = self
            .correlation
            .take()
            .ok_or_else(|| invalid("missing correlation ID"))?;
        value
            .try_into()
            .map_err(|_| invalid("correlation ID must contain 16 bytes"))
    }

    fn protocol_version(&self) -> io::Result<()> {
        if self.version != Some(PROTOCOL_VERSION as u64) {
            return Err(invalid("unsupported storage.v2 protocol version"));
        }
        Ok(())
    }

    fn authentication_token(&mut self) -> io::Result<[u8; AUTH_TOKEN_BYTES]> {
        let mut value = self
            .auth_token
            .take()
            .ok_or_else(|| invalid("missing authentication token"))?;
        if value.len() != AUTH_TOKEN_BYTES {
            value.zeroize();
            return Err(invalid("authentication token must contain 32 bytes"));
        }
        let mut token = [0_u8; AUTH_TOKEN_BYTES];
        token.copy_from_slice(&value);
        value.zeroize();
        Ok(token)
    }

    fn into_message(mut self) -> io::Result<Message> {
        match self.kind {
            Some(KIND_HELLO) => {
                self.exact(REQUIRED_HELLO_FIELDS)?;
                Ok(Message::Hello(Hello {
                    correlation_id: self.correlation()?,
                    minimum_version: narrow_u16(self.minimum_version, "minimum version")?,
                    maximum_version: narrow_u16(self.maximum_version, "maximum version")?,
                    schema_ids: self
                        .schema_ids
                        .take()
                        .ok_or_else(|| invalid("missing schemas"))?,
                    auth_token: self.authentication_token()?,
                }))
            }
            Some(KIND_REQUEST) => {
                self.exact(REQUIRED_REQUEST_FIELDS)?;
                self.protocol_version()?;
                Ok(Message::Request(Request {
                    correlation_id: self.correlation()?,
                    deadline_unix_ms: required(self.deadline, "deadline")?,
                    owner_id: required(self.owner, "owner")?,
                    tenant_id: self.tenant.ok_or_else(|| invalid("missing tenant"))?,
                    command_id: self
                        .command
                        .take()
                        .ok_or_else(|| invalid("missing command"))?,
                    schema_id: narrow_u32(self.schema, "schema")?,
                    operation: self
                        .operation
                        .take()
                        .ok_or_else(|| invalid("missing operation"))?,
                    payload: self
                        .payload
                        .take()
                        .ok_or_else(|| invalid("missing payload"))?,
                }))
            }
            Some(KIND_RESPONSE) => {
                self.exact(REQUIRED_RESPONSE_FIELDS)?;
                self.protocol_version()?;
                Ok(Message::Response(Response {
                    correlation_id: self.correlation()?,
                    schema_id: narrow_u32(self.schema, "schema")?,
                    payload: self
                        .payload
                        .take()
                        .ok_or_else(|| invalid("missing payload"))?,
                    status: narrow_u16(self.status, "status")?,
                    error_code: self
                        .error_code
                        .take()
                        .ok_or_else(|| invalid("missing error code"))?,
                    error_message: self
                        .error_message
                        .take()
                        .ok_or_else(|| invalid("missing error message"))?,
                    retryable: self.retryable.ok_or_else(|| invalid("missing retryable"))?,
                }))
            }
            Some(KIND_BLOB_CHUNK) => {
                self.exact(REQUIRED_BLOB_CHUNK_FIELDS)?;
                self.protocol_version()?;
                Ok(Message::BlobChunk(BlobChunk {
                    correlation_id: self.correlation()?,
                    deadline_unix_ms: required(self.deadline, "deadline")?,
                    owner_id: required(self.owner, "owner")?,
                    tenant_id: self.tenant.ok_or_else(|| invalid("missing tenant"))?,
                    command_id: self
                        .command
                        .take()
                        .ok_or_else(|| invalid("missing command ID field"))?,
                    schema_id: narrow_u32(self.schema, "schema")?,
                    payload: self
                        .payload
                        .take()
                        .ok_or_else(|| invalid("missing payload"))?,
                    stream_id: self
                        .stream
                        .take()
                        .ok_or_else(|| invalid("missing stream ID"))?
                        .try_into()
                        .map_err(|_| invalid("stream ID must contain 16 bytes"))?,
                    chunk_index: narrow_u32(self.chunk, "chunk index")?,
                    final_chunk: self
                        .final_chunk
                        .ok_or_else(|| invalid("missing final flag"))?,
                    total_payload_bytes: required(self.total_payload_bytes, "total payload bytes")?,
                }))
            }
            Some(KIND_RESPONSE_CHUNK) => {
                self.exact(REQUIRED_RESPONSE_CHUNK_FIELDS)?;
                self.protocol_version()?;
                Ok(Message::ResponseChunk(ResponseChunk {
                    correlation_id: self.correlation()?,
                    schema_id: narrow_u32(self.schema, "schema")?,
                    payload: self
                        .payload
                        .take()
                        .ok_or_else(|| invalid("missing payload"))?,
                    stream_id: self
                        .stream
                        .take()
                        .ok_or_else(|| invalid("missing stream ID"))?
                        .try_into()
                        .map_err(|_| invalid("stream ID must contain 16 bytes"))?,
                    chunk_index: narrow_u32(self.chunk, "chunk index")?,
                    final_chunk: self
                        .final_chunk
                        .ok_or_else(|| invalid("missing final flag"))?,
                }))
            }
            _ => Err(invalid("unknown storage.v2 message kind")),
        }
    }
}

fn required(value: Option<u64>, name: &str) -> io::Result<u64> {
    value.ok_or_else(|| invalid(format!("missing storage.v2 {name}")))
}

fn narrow_u32(value: Option<u64>, name: &str) -> io::Result<u32> {
    u32::try_from(required(value, name)?).map_err(|_| invalid(format!("{name} exceeds u32")))
}

fn narrow_u16(value: Option<u64>, name: &str) -> io::Result<u16> {
    u16::try_from(required(value, name)?).map_err(|_| invalid(format!("{name} exceeds u16")))
}

struct Decoder<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn is_finished(&self) -> bool {
        self.offset == self.bytes.len()
    }

    fn byte(&mut self) -> io::Result<u8> {
        let byte = *self
            .bytes
            .get(self.offset)
            .ok_or_else(|| invalid("truncated storage.v2 MessagePack"))?;
        self.offset += 1;
        Ok(byte)
    }

    fn take(&mut self, length: usize) -> io::Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| invalid("MessagePack length overflow"))?;
        let value = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| invalid("truncated storage.v2 MessagePack"))?;
        self.offset = end;
        Ok(value)
    }

    fn take_array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| invalid("truncated storage.v2 MessagePack"))
    }

    fn uint(&mut self) -> io::Result<u64> {
        let marker = self.byte()?;
        match marker {
            0x00..=0x7f => Ok(marker as u64),
            0xcc => {
                let value = self.byte()? as u64;
                (value >= 0x80)
                    .then_some(value)
                    .ok_or_else(|| invalid("non-canonical MessagePack integer"))
            }
            0xcd => {
                let value = u16::from_be_bytes(self.take_array()?) as u64;
                (value > u8::MAX as u64)
                    .then_some(value)
                    .ok_or_else(|| invalid("non-canonical MessagePack integer"))
            }
            0xce => {
                let value = u32::from_be_bytes(self.take_array()?) as u64;
                (value > u16::MAX as u64)
                    .then_some(value)
                    .ok_or_else(|| invalid("non-canonical MessagePack integer"))
            }
            0xcf => {
                let value = u64::from_be_bytes(self.take_array()?);
                (value > u32::MAX as u64)
                    .then_some(value)
                    .ok_or_else(|| invalid("non-canonical MessagePack integer"))
            }
            _ => Err(invalid("expected unsigned MessagePack integer")),
        }
    }

    fn map_length(&mut self) -> io::Result<usize> {
        let marker = self.byte()?;
        if (0x80..=0x8f).contains(&marker) {
            return Ok((marker & 0x0f) as usize);
        }
        if marker == 0xde {
            let length = u16::from_be_bytes(self.take_array()?) as usize;
            if length <= 15 {
                return Err(invalid(
                    "storage.v2 requires a canonical flat MessagePack map",
                ));
            }
            return Ok(length);
        }
        Err(invalid(
            "storage.v2 requires a canonical flat MessagePack map",
        ))
    }

    fn array_u32(&mut self, maximum: usize) -> io::Result<Vec<u32>> {
        let marker = self.byte()?;
        let length = if (0x90..=0x9f).contains(&marker) {
            (marker & 0x0f) as usize
        } else if marker == 0xdc {
            let length = u16::from_be_bytes(self.take_array()?) as usize;
            if length <= 15 {
                return Err(invalid("non-canonical MessagePack array"));
            }
            length
        } else {
            return Err(invalid("expected MessagePack array"));
        };
        if length > maximum {
            return Err(invalid("MessagePack array exceeds protocol bound"));
        }
        (0..length)
            .map(|_| u32::try_from(self.uint()?).map_err(|_| invalid("schema ID exceeds u32")))
            .collect()
    }

    fn binary(&mut self, maximum: usize) -> io::Result<Vec<u8>> {
        let marker = self.byte()?;
        let length = match marker {
            0xc4 => self.byte()? as usize,
            0xc5 => {
                let value = u16::from_be_bytes(self.take_array()?) as usize;
                if value <= u8::MAX as usize {
                    return Err(invalid("non-canonical MessagePack binary"));
                }
                value
            }
            0xc6 => {
                let value = u32::from_be_bytes(self.take_array()?) as usize;
                if value <= u16::MAX as usize {
                    return Err(invalid("non-canonical MessagePack binary"));
                }
                value
            }
            _ => return Err(invalid("expected MessagePack binary")),
        };
        if length > maximum {
            return Err(invalid("MessagePack binary exceeds protocol bound"));
        }
        Ok(self.take(length)?.to_vec())
    }

    fn string(&mut self, maximum: usize) -> io::Result<String> {
        let marker = self.byte()?;
        let length = if (0xa0..=0xbf).contains(&marker) {
            (marker & 0x1f) as usize
        } else {
            match marker {
                0xd9 => {
                    let value = self.byte()? as usize;
                    if value <= 31 {
                        return Err(invalid("non-canonical MessagePack string"));
                    }
                    value
                }
                0xda => {
                    let value = u16::from_be_bytes(self.take_array()?) as usize;
                    if value <= u8::MAX as usize {
                        return Err(invalid("non-canonical MessagePack string"));
                    }
                    value
                }
                0xdb => {
                    let value = u32::from_be_bytes(self.take_array()?) as usize;
                    if value <= u16::MAX as usize {
                        return Err(invalid("non-canonical MessagePack string"));
                    }
                    value
                }
                _ => return Err(invalid("expected MessagePack string")),
            }
        };
        if length > maximum {
            return Err(invalid("MessagePack string exceeds protocol bound"));
        }
        String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| invalid("MessagePack string is not UTF-8"))
    }

    fn optional_uint(&mut self) -> io::Result<Option<u64>> {
        if self.bytes.get(self.offset) == Some(&0xc0) {
            self.offset += 1;
            Ok(None)
        } else {
            self.uint().map(Some)
        }
    }

    fn optional_string(&mut self, maximum: usize) -> io::Result<Option<String>> {
        if self.bytes.get(self.offset) == Some(&0xc0) {
            self.offset += 1;
            Ok(None)
        } else {
            self.string(maximum).map(Some)
        }
    }

    fn boolean(&mut self) -> io::Result<bool> {
        match self.byte()? {
            0xc2 => Ok(false),
            0xc3 => Ok(true),
            _ => Err(invalid("expected MessagePack boolean")),
        }
    }

    fn fields(&mut self) -> io::Result<Fields> {
        let count = self.map_length()?;
        let mut fields = Fields::default();
        let mut previous = None;
        for index in 0..count {
            let field = self.uint()?;
            if (index == 0 && field != FIELD_KIND)
                || field > FIELD_TOTAL_PAYLOAD_BYTES
                || previous.is_some_and(|previous| field <= previous)
            {
                return Err(invalid("unknown, duplicate, or unordered storage.v2 field"));
            }
            previous = Some(field);
            fields.seen |= 1_u64 << field;
            match field {
                FIELD_KIND => fields.kind = Some(self.uint()?),
                FIELD_PROTOCOL_VERSION => fields.version = Some(self.uint()?),
                FIELD_CORRELATION_ID => fields.correlation = Some(self.binary(16)?),
                FIELD_DEADLINE_UNIX_MS => fields.deadline = Some(self.uint()?),
                FIELD_OWNER_ID => fields.owner = Some(self.uint()?),
                FIELD_TENANT_ID => fields.tenant = Some(self.optional_uint()?),
                FIELD_COMMAND_ID => {
                    fields.command = Some(self.optional_string(MAX_COMMAND_ID_BYTES)?)
                }
                FIELD_SCHEMA_ID => fields.schema = Some(self.uint()?),
                FIELD_OPERATION => fields.operation = Some(self.string(MAX_OPERATION_BYTES)?),
                FIELD_PAYLOAD => {
                    let maximum =
                        if matches!(fields.kind, Some(KIND_BLOB_CHUNK | KIND_RESPONSE_CHUNK)) {
                            MAX_BLOB_CHUNK_BYTES
                        } else {
                            MAX_PAYLOAD_BYTES
                        };
                    fields.payload = Some(self.binary(maximum)?);
                }
                FIELD_STATUS => fields.status = Some(self.uint()?),
                FIELD_ERROR_CODE => {
                    fields.error_code = Some(self.optional_string(MAX_ERROR_CODE_BYTES)?)
                }
                FIELD_ERROR_MESSAGE => {
                    fields.error_message = Some(self.optional_string(MAX_ERROR_MESSAGE_BYTES)?)
                }
                FIELD_RETRYABLE => fields.retryable = Some(self.boolean()?),
                FIELD_STREAM_ID => fields.stream = Some(self.binary(16)?),
                FIELD_CHUNK_INDEX => fields.chunk = Some(self.uint()?),
                FIELD_FINAL => fields.final_chunk = Some(self.boolean()?),
                FIELD_MINIMUM_VERSION => fields.minimum_version = Some(self.uint()?),
                FIELD_MAXIMUM_VERSION => fields.maximum_version = Some(self.uint()?),
                FIELD_SCHEMA_IDS => fields.schema_ids = Some(self.array_u32(MAX_SCHEMA_IDS)?),
                FIELD_AUTH_TOKEN => fields.auth_token = Some(self.binary(AUTH_TOKEN_BYTES)?),
                FIELD_TOTAL_PAYLOAD_BYTES => fields.total_payload_bytes = Some(self.uint()?),
                _ => return Err(invalid("unknown storage.v2 field")),
            }
        }
        Ok(fields)
    }
}

#[cfg(test)]
#[path = "storage_protocol_tests.rs"]
mod tests;
