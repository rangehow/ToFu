use super::*;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A malicious `Read` that reports more bytes than the 1-byte buffer it
/// was given; the framing layer must fail closed instead of panicking.
struct OverrunningReader;

impl Read for OverrunningReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        Ok(buffer.len() + 1)
    }
}

#[derive(Clone, Debug)]
struct TestFrameBudget {
    shared: Arc<std::sync::Mutex<TestFrameBudgetMetrics>>,
    memory_hint_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct TestFrameBudgetMetrics {
    in_flight_frames: usize,
    in_flight_bytes: usize,
    memory_buffer_bytes: usize,
    file_buffer_bytes: usize,
}

struct TestFrameGuard {
    shared: Arc<std::sync::Mutex<TestFrameBudgetMetrics>>,
    bytes: usize,
    spilled: bool,
}

impl Drop for TestFrameGuard {
    fn drop(&mut self) {
        let mut state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight_frames -= 1;
        state.in_flight_bytes -= self.bytes;
        if self.spilled {
            state.file_buffer_bytes -= self.bytes;
        } else {
            state.memory_buffer_bytes -= self.bytes;
        }
    }
}

impl TestFrameBudget {
    fn new(memory_hint_bytes: usize) -> Self {
        Self {
            shared: Arc::default(),
            memory_hint_bytes,
        }
    }

    fn admit(&self, bytes: usize) -> TestFrameGuard {
        let mut state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight_frames += 1;
        state.in_flight_bytes += bytes;
        state.memory_buffer_bytes += bytes;
        TestFrameGuard {
            shared: Arc::clone(&self.shared),
            bytes,
            spilled: false,
        }
    }

    fn plan_frame(&self, bytes: usize) -> FrameBufferPlan<TestFrameGuard> {
        let mut state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let spilled = state
            .memory_buffer_bytes
            .checked_add(bytes)
            .is_none_or(|next| next > self.memory_hint_bytes);
        state.in_flight_frames += 1;
        state.in_flight_bytes += bytes;
        if spilled {
            state.file_buffer_bytes += bytes;
        } else {
            state.memory_buffer_bytes += bytes;
        }
        FrameBufferPlan {
            guard: TestFrameGuard {
                shared: Arc::clone(&self.shared),
                bytes,
                spilled,
            },
            spilled,
        }
    }

    fn metrics(&self) -> TestFrameBudgetMetrics {
        *self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[test]
fn derive_auth_token_is_bounded_and_deterministic() {
    let secret = [b'x'; 32];
    let token = derive_auth_token(&secret).unwrap();
    assert_ne!(token, secret);
    assert_eq!(token, derive_auth_token(&secret).unwrap());
    for bad in [&[b'x'; 31][..], &[b'x'; 257][..], &[0xff; 32][..]] {
        let err = derive_auth_token(bad).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            "TOFU_STORAGE_TOKEN must contain 32..256 ASCII bytes"
        );
    }
}

#[test]
fn shared_tofudb_ir_constants_match_contract() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/tofudb_ir_v1.json");
    let text = std::fs::read_to_string(&path).expect("read tofudb_ir_v1.json");
    let document: serde_json::Value = serde_json::from_str(&text).expect("parse tofudb_ir_v1.json");
    assert_eq!(
        document["eventFormat"]["version"].as_u64(),
        Some(u64::from(EVENT_FORMAT_VERSION))
    );
    let turns = document["logicalTables"]
        .as_array()
        .expect("logicalTables")
        .iter()
        .find(|table| table.get("maximumTurnProjectionTextAppendBytes").is_some())
        .expect("turns table with maximumTurnProjectionTextAppendBytes");
    assert_eq!(
        turns["maximumTurnProjectionTextAppendBytes"].as_u64(),
        u64::try_from(MAX_TURN_PROJECTION_TEXT_APPEND_BYTES).ok()
    );
}

#[test]
fn spilled_frames_roundtrip_with_exact_byte_ownership_and_unrelated_held_ram() {
    let budget = TestFrameBudget::new(MAX_FRAME_BODY_BYTES);
    let held = budget.plan_frame(MAX_FRAME_BODY_BYTES);
    let message = request();
    let mut frame = Vec::new();
    write_frame_with_buffer_plan(&mut frame, &message, |bytes| Ok(budget.plan_frame(bytes)))
        .unwrap();
    assert_eq!(
        read_frame_or_eof_with_buffer_plan(&mut Cursor::new(frame), |bytes| {
            Ok(budget.plan_frame(bytes))
        })
        .unwrap(),
        Some(message)
    );
    assert_eq!(budget.metrics().memory_buffer_bytes, MAX_FRAME_BODY_BYTES);
    assert_eq!(budget.metrics().file_buffer_bytes, 0);
    drop(held);
    assert_eq!(budget.metrics().in_flight_bytes, 0);
}

#[test]
fn spilled_corruption_and_truncation_release_every_reservation() {
    let budget = TestFrameBudget::new(MAX_FRAME_BODY_BYTES);
    let held = budget.plan_frame(MAX_FRAME_BODY_BYTES);
    let mut encoded = Vec::new();
    write_frame(&mut encoded, &request()).unwrap();
    let mut corrupted = encoded.clone();
    *corrupted.last_mut().unwrap() ^= 1;
    for (frame, expected_kind) in [
        (corrupted, io::ErrorKind::InvalidData),
        (
            encoded[..encoded.len() - 5].to_vec(),
            io::ErrorKind::InvalidData,
        ),
    ] {
        let err = read_frame_or_eof_with_buffer_plan(&mut Cursor::new(frame), |bytes| {
            Ok(budget.plan_frame(bytes))
        })
        .unwrap_err();
        assert_eq!(err.kind(), expected_kind);
        assert_eq!(budget.metrics().file_buffer_bytes, 0);
        assert_eq!(budget.metrics().in_flight_bytes, MAX_FRAME_BODY_BYTES);
    }
    drop(held);
    assert_eq!(budget.metrics().in_flight_bytes, 0);
}

#[test]
fn spilled_secret_body_zeroizes_before_private_file_retirement() {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&[0xAB; 64]).unwrap();
    let observer = file.try_clone().unwrap();
    let body = FrameBody::from_file(
        ScratchFrameFile {
            file,
            secret_class: true,
        },
        true,
    )
    .unwrap();
    assert_eq!(&body[..], &[0xAB; 64]);
    drop(body);
    use std::io::{Seek, SeekFrom};
    let mut observer = observer;
    observer.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = Vec::new();
    observer.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, vec![0; 64]);
}

#[test]
fn frame_read_overrun_is_an_error_not_a_panic() {
    let mut reader = OverrunningReader;
    let error = read_frame(&mut reader).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("frame read overran"));

    let mut reader = OverrunningReader;
    let error = read_frame_or_eof_with_admission(&mut reader, |_| Ok(())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("frame read overran"));

    let mut reader = OverrunningReader;
    let error = read_frame_or_idle_with_admission(&mut reader, |_| Ok(())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("frame read overran"));
}

#[test]
fn frame_body_hygiene_is_classified_by_bearer_material() {
    let hello = Message::Hello(Hello {
        correlation_id: [1; 16],
        minimum_version: 2,
        maximum_version: 2,
        schema_ids: vec![57],
        auth_token: [9; 32],
    });
    assert!(hello.body_is_secret_class());
    for operation in [
        "credential.create",
        "provider.update",
        "billing.redeem_code.apply",
        "oauth.exchange",
        "migration.conversation.restore",
        "tenant.user.authentication",
        "tenant.user.create",
        "tenant.user.patch",
        "model_routing_secret.set",
        "channel.token.put",
        "desktop_pairing.issue",
    ] {
        let mut secret_request = match request() {
            Message::Request(request) => request,
            _ => unreachable!(),
        };
        secret_request.operation = operation.to_owned();
        assert!(
            Message::Request(secret_request).body_is_secret_class(),
            "{operation} must stay zeroized"
        );
    }
    for operation in [
        "turn.append_settled",
        "conversation.turn.append",
        "record.put",
        "conversation.search",
        "artifact.create",
        "tenant.user.list",
    ] {
        let mut content_request = match request() {
            Message::Request(request) => request,
            _ => unreachable!(),
        };
        content_request.operation = operation.to_owned();
        assert!(
            !Message::Request(content_request).body_is_secret_class(),
            "{operation} is user content, not bearer material"
        );
    }
    let response = Message::Response(Response {
        correlation_id: [2; 16],
        schema_id: 57,
        payload: b"payload".to_vec(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    });
    assert!(!response.body_is_secret_class());
}

#[test]
fn put_map_and_decoder_support_maps_larger_than_fixmap_and_u64_field_masks() {
    let mut small = Vec::new();
    put_map(&mut small, 15);
    assert_eq!(small, vec![0x8f]);
    assert_eq!(Decoder::new(&small).map_length().unwrap(), 15);

    let mut medium = Vec::new();
    put_map(&mut medium, 16);
    assert_eq!(medium, vec![0xde, 0x00, 0x10]);
    assert_eq!(Decoder::new(&medium).map_length().unwrap(), 16);

    let mut larger = Vec::new();
    put_map(&mut larger, 300);
    assert_eq!(larger, vec![0xde, 0x01, 0x2c]);
    assert_eq!(Decoder::new(&larger).map_length().unwrap(), 300);

    // Non-canonical 0xde encoding for <= 15 entries is still rejected.
    let err = Decoder::new(&[0xde, 0x00, 0x0f]).map_length().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Fields::seen is u64 so high field IDs (>= 32) never overflow shift masks.
    let mut fields = Fields::default();
    fields.seen |= 1_u64 << 40;
    assert!(fields.exact(&[40]).is_ok());
    assert!(fields.exact(&[41]).is_err());
}

#[test]
fn frame_body_zeroes_only_secret_class_buffers() {
    let mut secret = FrameBody::new(vec![7_u8; 64], true);
    secret
        .bytes
        .as_mut_slice()
        .iter_mut()
        .for_each(|byte| *byte = 0xAB);
    drop(secret);
    let content = FrameBody::new(vec![7_u8; 64], false);
    let bytes = content.to_vec();
    drop(content);
    assert!(bytes.iter().all(|byte| *byte == 7));
}

fn request() -> Message {
    Message::Request(Request {
        correlation_id: [7; 16],
        deadline_unix_ms: 9_000,
        owner_id: 41,
        tenant_id: Some(3),
        command_id: Some("command-1".to_owned()),
        schema_id: 57,
        operation: "conversation.turn.append".to_owned(),
        payload: b"payload".to_vec(),
    })
}

fn messages() -> Vec<Message> {
    vec![
        Message::Hello(Hello {
            correlation_id: [1; 16],
            minimum_version: 1,
            maximum_version: 2,
            schema_ids: vec![56, 57],
            auth_token: [9; AUTH_TOKEN_BYTES],
        }),
        request(),
        Message::Response(Response {
            correlation_id: [7; 16],
            schema_id: 57,
            payload: b"result".to_vec(),
            status: 0,
            error_code: None,
            error_message: None,
            retryable: false,
        }),
        Message::Response(Response {
            correlation_id: [8; 16],
            schema_id: 57,
            payload: Vec::new(),
            status: 409,
            error_code: Some("serialization_conflict".to_owned()),
            error_message: Some("range witness changed".to_owned()),
            retryable: true,
        }),
        Message::BlobChunk(BlobChunk {
            correlation_id: [9; 16],
            deadline_unix_ms: 10_000,
            owner_id: 41,
            tenant_id: None,
            command_id: Some("command-blob".to_owned()),
            schema_id: 57,
            payload: vec![5; 1024],
            stream_id: [4; 16],
            chunk_index: 12,
            final_chunk: true,
            total_payload_bytes: 1024,
        }),
        Message::ResponseChunk(ResponseChunk {
            correlation_id: [10; 16],
            schema_id: 57,
            payload: vec![6; 1024],
            stream_id: [5; 16],
            chunk_index: 3,
            final_chunk: false,
        }),
    ]
}

#[test]
fn query_blob_chunks_round_trip_without_command_id() {
    let mut chunk = messages()
        .into_iter()
        .find_map(|message| match message {
            Message::BlobChunk(chunk) => Some(chunk),
            _ => None,
        })
        .unwrap();
    chunk.command_id = None;
    let message = Message::BlobChunk(chunk);
    assert_eq!(
        Message::decode_body(&message.encode_body().unwrap()).unwrap(),
        message
    );
}

struct ChunkedReader {
    bytes: Vec<u8>,
    offset: usize,
    maximum_chunk: usize,
}

impl Read for ChunkedReader {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        if self.offset == self.bytes.len() {
            return Ok(0);
        }
        let length = target
            .len()
            .min(self.maximum_chunk)
            .min(self.bytes.len() - self.offset);
        target[..length].copy_from_slice(&self.bytes[self.offset..self.offset + length]);
        self.offset += length;
        Ok(length)
    }
}

#[test]
fn every_message_round_trips_through_fragmented_crc_frame() {
    for message in messages() {
        let body = message.encode_body().unwrap();
        assert_eq!(Message::decode_body(&body).unwrap(), message);
        let mut frame = Vec::new();
        assert_eq!(write_frame(&mut frame, &message).unwrap(), frame.len());
        let mut reader = ChunkedReader {
            bytes: frame,
            offset: 0,
            maximum_chunk: 3,
        };
        assert_eq!(read_frame(&mut reader).unwrap(), message);
    }
}

struct PartialVectoredWriter {
    bytes: Vec<u8>,
    maximum_chunk: usize,
    interrupt_once: bool,
    failure_after: Option<usize>,
    overrun: bool,
}

impl Write for PartialVectoredWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(bytes)])
    }
    fn write_vectored(&mut self, buffers: &[IoSlice<'_>]) -> io::Result<usize> {
        if std::mem::take(&mut self.interrupt_once) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self
            .failure_after
            .is_some_and(|limit| self.bytes.len() >= limit)
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.overrun {
            return Ok(buffers.iter().map(|buffer| buffer.len()).sum::<usize>() + 1);
        }
        let before = self.bytes.len();
        let available = self
            .failure_after
            .unwrap_or(usize::MAX)
            .saturating_sub(before);
        let mut remaining = self.maximum_chunk.min(available);
        for buffer in buffers {
            let count = buffer.len().min(remaining);
            self.bytes.extend_from_slice(&buffer[..count]);
            remaining -= count;
        }
        Ok(self.bytes.len() - before)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn vectored_frame_retries_interruption_and_short_writes_across_all_boundaries() {
    for message in messages() {
        let mut expected = Vec::new();
        write_frame(&mut expected, &message).unwrap();
        for maximum_chunk in [1, 3, 4, 5, 7, 63, usize::MAX] {
            let mut writer = PartialVectoredWriter {
                bytes: Vec::new(),
                maximum_chunk,
                interrupt_once: true,
                failure_after: None,
                overrun: false,
            };
            assert_eq!(write_frame(&mut writer, &message).unwrap(), expected.len());
            assert_eq!(writer.bytes, expected);
            assert_eq!(read_frame(&mut Cursor::new(writer.bytes)).unwrap(), message);
        }
    }
}

#[test]
fn vectored_frame_zero_error_and_nonconforming_overrun_never_acknowledge_completion() {
    let mut expected = Vec::new();
    write_frame(&mut expected, &request()).unwrap();
    for boundary in [0, 1, 4, 5, expected.len() - 4, expected.len() - 1] {
        let mut writer = PartialVectoredWriter {
            bytes: Vec::new(),
            maximum_chunk: 3,
            interrupt_once: true,
            failure_after: Some(boundary),
            overrun: false,
        };
        assert_eq!(
            write_frame(&mut writer, &request()).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(writer.bytes, expected[..boundary]);
    }
    for (maximum_chunk, overrun, kind) in [
        (0, false, io::ErrorKind::WriteZero),
        (1, true, io::ErrorKind::InvalidData),
    ] {
        let mut writer = PartialVectoredWriter {
            bytes: Vec::new(),
            maximum_chunk,
            interrupt_once: false,
            failure_after: None,
            overrun,
        };
        assert_eq!(
            write_frame(&mut writer, &request()).unwrap_err().kind(),
            kind
        );
        assert!(writer.bytes.is_empty());
    }
}

#[test]
fn every_truncated_prefix_and_corrupt_checksum_fails_closed() {
    let mut frame = Vec::new();
    write_frame(&mut frame, &request()).unwrap();
    for length in 0..frame.len() {
        let err = read_frame(&mut Cursor::new(&frame[..length])).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
            ),
            "unexpected error kind {:?} at length {length}",
            err.kind()
        );
    }
    let mut corrupt = frame.clone();
    let body_offset = 4;
    corrupt[body_offset + 5] ^= 0x40;
    assert_eq!(
        read_frame(&mut Cursor::new(corrupt)).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn oversized_declared_length_is_rejected_before_payload_read() {
    let prefix = ((MAX_FRAME_BODY_BYTES + 1) as u32).to_be_bytes();
    assert_eq!(
        read_frame(&mut Cursor::new(prefix)).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

struct AlwaysStalledReader;

impl Read for AlwaysStalledReader {
    fn read(&mut self, _target: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::WouldBlock))
    }
}

struct FirstByteThenStalledReader {
    delivered: bool,
}

impl Read for FirstByteThenStalledReader {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        if self.delivered {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        self.delivered = true;
        target[0] = 0;
        Ok(1)
    }
}

#[test]
fn lapsed_wait_for_a_frames_first_byte_is_classified_idle_not_errored() {
    // The connection loop re-arms this wait instead of killing a healthy
    // pooled session; EOF and delivered frames keep their own outcomes.
    assert!(matches!(
        read_frame_or_idle_with_admission(&mut AlwaysStalledReader, |_| Ok(())).unwrap(),
        FrameRead::IdleLapsed
    ));
    assert!(matches!(
        read_frame_or_idle_with_admission(&mut Cursor::new(Vec::new()), |_| Ok(())).unwrap(),
        FrameRead::Eof
    ));
    let mut frame = Vec::new();
    write_frame(&mut frame, &request()).unwrap();
    assert!(matches!(
        read_frame_or_idle_with_admission(&mut Cursor::new(frame), |_| Ok(())).unwrap(),
        FrameRead::Message(_)
    ));
}

#[test]
fn stall_after_the_first_byte_stays_a_mid_frame_error() {
    assert_eq!(
        read_frame_or_idle_with_admission(
            &mut FirstByteThenStalledReader { delivered: false },
            |_| Ok(())
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn decoder_rejects_noncanonical_and_nonflat_messagepack() {
    for bytes in [&[0xcc, 2][..], &[0xcd, 0, 255][..]] {
        let err = Decoder::new(bytes).uint().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "non-canonical MessagePack integer");
    }
    let map_err = Decoder::new(&[0xde, 0, 1]).map_length().unwrap_err();
    assert_eq!(map_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        map_err.to_string(),
        "storage.v2 requires a canonical flat MessagePack map"
    );

    let mut duplicate = Vec::new();
    put_map(&mut duplicate, 2);
    put_field_uint(&mut duplicate, 0, KIND_REQUEST);
    put_field_uint(&mut duplicate, 0, KIND_REQUEST);
    let dup_err = Message::decode_body(&duplicate).unwrap_err();
    assert_eq!(dup_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        dup_err.to_string(),
        "unknown, duplicate, or unordered storage.v2 field"
    );

    let mut unexpected = Vec::new();
    put_map(&mut unexpected, 2);
    put_field_uint(&mut unexpected, 0, KIND_REQUEST);
    put_field_uint(&mut unexpected, 21, 1);
    let unexp_err = Message::decode_body(&unexpected).unwrap_err();
    assert_eq!(unexp_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        unexp_err.to_string(),
        "storage.v2 message field set mismatch"
    );

    let mut unknown = Vec::new();
    put_map(&mut unknown, 2);
    put_field_uint(&mut unknown, 0, KIND_REQUEST);
    put_field_uint(&mut unknown, 22, 1);
    let unk_err = Message::decode_body(&unknown).unwrap_err();
    assert_eq!(unk_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        unk_err.to_string(),
        "unknown, duplicate, or unordered storage.v2 field"
    );
}

#[test]
fn response_success_and_failure_shapes_are_mutually_exclusive() {
    let invalid = [
        (
            Message::Response(Response {
                correlation_id: [1; 16],
                schema_id: 57,
                payload: Vec::new(),
                status: 0,
                error_code: Some("error".to_owned()),
                error_message: Some("message".to_owned()),
                retryable: false,
            }),
            "successful response carries error fields",
        ),
        (
            Message::Response(Response {
                correlation_id: [1; 16],
                schema_id: 57,
                payload: b"must-be-empty".to_vec(),
                status: 500,
                error_code: Some("error".to_owned()),
                error_message: Some("message".to_owned()),
                retryable: false,
            }),
            "invalid failed response envelope",
        ),
    ];
    for (message, expected_msg) in invalid {
        let err = message.encode_body().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), expected_msg);
    }
}

#[test]
fn identity_text_blob_and_negotiation_bounds_are_enforced() {
    let invalid = [
        (
            Message::BlobChunk(BlobChunk {
                correlation_id: [1; 16],
                deadline_unix_ms: 1,
                owner_id: 1,
                tenant_id: None,
                command_id: Some("command".to_owned()),
                schema_id: 57,
                payload: vec![0; MAX_BLOB_CHUNK_BYTES + 1],
                stream_id: [2; 16],
                chunk_index: 0,
                final_chunk: false,
                total_payload_bytes: (MAX_BLOB_CHUNK_BYTES + 1) as u64,
            }),
            "invalid storage.v2 blob chunk bound",
        ),
        (
            Message::BlobChunk(BlobChunk {
                correlation_id: [1; 16],
                deadline_unix_ms: 1,
                owner_id: 1,
                tenant_id: None,
                command_id: Some("command".to_owned()),
                schema_id: 57,
                payload: vec![1],
                stream_id: [2; 16],
                chunk_index: 0,
                final_chunk: false,
                total_payload_bytes: 0,
            }),
            "invalid storage.v2 blob chunk bound",
        ),
        (
            Message::Hello(Hello {
                correlation_id: [1; 16],
                minimum_version: 2,
                maximum_version: 2,
                schema_ids: vec![57, 57],
                auth_token: [9; AUTH_TOKEN_BYTES],
            }),
            "invalid storage.v2 hello negotiation",
        ),
        (
            Message::Hello(Hello {
                correlation_id: [1; 16],
                minimum_version: 2,
                maximum_version: 2,
                schema_ids: vec![57],
                auth_token: [0; AUTH_TOKEN_BYTES],
            }),
            "invalid storage.v2 hello negotiation",
        ),
        (
            Message::Request(Request {
                correlation_id: [0; 16],
                deadline_unix_ms: 1,
                owner_id: 1,
                tenant_id: None,
                command_id: None,
                schema_id: 57,
                operation: "query".to_owned(),
                payload: Vec::new(),
            }),
            "storage.v2 correlation ID may not be zero",
        ),
        (
            Message::Request(Request {
                correlation_id: [1; 16],
                deadline_unix_ms: 1,
                owner_id: 0,
                tenant_id: None,
                command_id: None,
                schema_id: 57,
                operation: "query".to_owned(),
                payload: Vec::new(),
            }),
            "storage.v2 owner, tenant, and schema IDs must be positive",
        ),
    ];
    for (message, expected_msg) in invalid {
        let err = message.encode_body().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), expected_msg);
    }
}

#[test]
fn deadline_converts_to_a_bounded_remaining_duration() {
    let Message::Request(request) = request() else {
        unreachable!()
    };
    assert_eq!(
        request.remaining_at(8_750).unwrap(),
        std::time::Duration::from_millis(250)
    );
    assert_eq!(
        request.remaining_at(9_000).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(
        request.remaining_at(10_000).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn hello_selects_the_highest_common_schema_or_rejects() {
    let hello = Hello {
        correlation_id: [1; 16],
        minimum_version: 1,
        maximum_version: 3,
        schema_ids: vec![55, 57, 60],
        auth_token: [9; AUTH_TOKEN_BYTES],
    };
    assert_eq!(
        hello.negotiate(&[54, 57, 59]).unwrap(),
        NegotiatedProtocol {
            protocol_version: 2,
            schema_id: 57,
        }
    );
    assert_eq!(
        hello.negotiate(&[54, 56]).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        hello.negotiate(&[57, 57]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let rendered = format!("{hello:?}");
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("9, 9"));
}

struct AdmissionGuard(Arc<AtomicUsize>);

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[test]
fn admission_precedes_frame_allocation_and_covers_codec_lifetime() {
    let mut frame = Vec::new();
    let active = Arc::new(AtomicUsize::new(0));
    let write_active = Arc::clone(&active);
    write_frame_with_admission(&mut frame, &request(), |reserved| {
        assert_eq!(reserved, request().encoded_body_length().unwrap());
        write_active.fetch_add(1, Ordering::SeqCst);
        Ok(AdmissionGuard(Arc::clone(&write_active)))
    })
    .unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 0);

    let declared = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
    let read_active = Arc::clone(&active);
    let decoded = read_frame_with_admission(&mut Cursor::new(frame), |reserved| {
        assert_eq!(reserved, declared);
        read_active.fetch_add(1, Ordering::SeqCst);
        Ok(AdmissionGuard(Arc::clone(&read_active)))
    })
    .unwrap();
    assert_eq!(decoded, request());
    assert_eq!(active.load(Ordering::SeqCst), 0);

    let calls = AtomicUsize::new(0);
    let prefix = ((MAX_FRAME_BODY_BYTES + 1) as u32).to_be_bytes();
    let oversized_err = read_frame_with_admission(&mut Cursor::new(prefix), |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
    .unwrap_err();
    assert_eq!(oversized_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

struct CountingReader {
    inner: Cursor<Vec<u8>>,
    reads: usize,
}

impl Read for CountingReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if !bytes.is_empty() {
            self.reads += 1;
        }
        self.inner.read(bytes)
    }
}

#[test]
fn available_frame_uses_bounded_reads_and_never_prefetches_the_next_frame() {
    let mut frame = Vec::new();
    write_frame(&mut frame, &request()).unwrap();
    let frame_bytes = frame.len();
    frame.extend_from_within(..);
    let mut reader = CountingReader {
        inner: Cursor::new(frame),
        reads: 0,
    };
    assert_eq!(read_frame(&mut reader).unwrap(), request());
    assert_eq!(reader.inner.position(), frame_bytes as u64);
    assert_eq!(reader.reads, 2);
    assert_eq!(read_frame(&mut reader).unwrap(), request());
}

#[test]
fn every_body_and_checksum_truncation_keeps_its_error_class() {
    let mut frame = Vec::new();
    write_frame(&mut frame, &request()).unwrap();
    let body_length = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
    for received in 0..frame.len() {
        let error = read_frame(&mut Cursor::new(frame[..received].to_vec())).unwrap_err();
        let expected = if received < 4 || received >= 4 + body_length {
            io::ErrorKind::UnexpectedEof
        } else {
            io::ErrorKind::InvalidData
        };
        assert_eq!(error.kind(), expected, "received {received}");
    }
}

#[test]
fn rejected_frame_admission_does_not_read_body_or_trailer() {
    let mut frame = Vec::new();
    write_frame(&mut frame, &request()).unwrap();
    let mut reader = CountingReader {
        inner: Cursor::new(frame),
        reads: 0,
    };
    let error = read_frame_with_admission(&mut reader, |_| -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "test budget exhausted",
        ))
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(reader.inner.position(), 4);
}

#[test]
fn counted_encoding_matches_message_and_binary_length_boundaries() {
    for message in messages() {
        assert_eq!(
            message.encoded_body_length().unwrap(),
            message.encode_body().unwrap().len()
        );
        if let Message::Response(mut response) = message {
            if response.status != 0 {
                continue;
            }
            for length in [0, 1, 31, 32, 255, 256, 65535, 65536] {
                response.payload = vec![7; length];
                let message = Message::Response(response.clone());
                assert_eq!(
                    message.encoded_body_length().unwrap(),
                    message.encode_body().unwrap().len()
                );
            }
        }
    }
}

#[test]
fn small_blocked_writes_charge_real_bytes_with_the_same_aggregate_budget() {
    use std::sync::{Condvar, Mutex};
    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.0 .1.notify_all();
        }
    }
    struct BlockedWriter {
        arrived: std::sync::mpsc::Sender<bool>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        entered: bool,
    }
    impl Write for BlockedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.entered {
                self.entered = true;
                self.arrived.send(true).unwrap();
                let mut released = self.gate.0.lock().unwrap();
                while !*released {
                    released = self.gate.1.wait(released).unwrap();
                }
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let budget = TestFrameBudget::new(16 * MAX_FRAME_BODY_BYTES);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (arrived, events) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let release = Release(Arc::clone(&gate));
        let mut handles = Vec::new();
        for _ in 0..32 {
            let budget = budget.clone();
            let gate = Arc::clone(&gate);
            let arrived = arrived.clone();
            handles.push(scope.spawn(move || {
                let mut writer = BlockedWriter {
                    arrived: arrived.clone(),
                    gate,
                    entered: false,
                };
                let result = write_frame_with_admission(&mut writer, &request(), |size| {
                    Ok(budget.admit(size))
                });
                if result.is_err() {
                    arrived.send(false).unwrap();
                }
                result
            }));
        }
        let admitted = (0..32)
            .map(|_| {
                events
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
            })
            .filter(|x| *x)
            .count();
        let metrics = budget.metrics();
        drop(release);
        let outcomes = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(admitted, 32);
        assert_eq!(
            metrics.in_flight_bytes,
            32 * request().encoded_body_length().unwrap()
        );
        for outcome in outcomes {
            outcome.expect("admitted write must complete without error");
        }
    });
    assert_eq!(budget.metrics().in_flight_bytes, 0);
    assert_eq!(budget.metrics().in_flight_frames, 0);
}

#[test]
fn borrowed_request_and_blob_chunk_frames_match_owned_write_frame_byte_for_byte() {
    let mut scratch = Vec::new();
    for length in [0, 1, 31, 32, 255, 256, 65535, 65536] {
        for (op, cmd) in [
            ("record.get", None),
            ("credential.put", Some("cmd-secret-1".to_owned())),
        ] {
            let req = Request {
                correlation_id: [0xAB; 16],
                deadline_unix_ms: 1_700_000_000_000,
                owner_id: 42,
                tenant_id: Some(7),
                command_id: cmd,
                schema_id: 3,
                operation: op.to_owned(),
                payload: vec![0x5A; length],
            };
            let mut owned_wire = Vec::new();
            let owned_n = write_frame(&mut owned_wire, &Message::Request(req.clone())).unwrap();

            let mut borrowed_wire = Vec::new();
            let borrowed_n =
                write_request_frame(&mut borrowed_wire, &req.as_ref(), &mut scratch).unwrap();
            assert_eq!(owned_n, borrowed_n);
            assert_eq!(owned_wire, borrowed_wire);

            let mut encoded_wire = Vec::new();
            let encoded_n = encode_request_frame_into(&mut encoded_wire, &req.as_ref()).unwrap();
            assert_eq!(owned_n, encoded_n);
            assert_eq!(owned_wire, encoded_wire);

            let appended = encode_request_frame_into(&mut encoded_wire, &req.as_ref()).unwrap();
            assert_eq!(appended, owned_n);
            assert_eq!(&encoded_wire[..owned_n], owned_wire);
            assert_eq!(&encoded_wire[owned_n..], owned_wire);
            let invalid = RequestRef {
                operation: "",
                ..req.as_ref()
            };
            assert!(encode_request_frame_into(&mut encoded_wire, &invalid).is_err());
            assert_eq!(encoded_wire.len(), 2 * owned_n);

            let decoded = read_frame(&mut borrowed_wire.as_slice()).unwrap();
            assert_eq!(decoded, Message::Request(req));
        }
    }

    for length in [1, 255, 256, 65535, 65536] {
        let chunk = BlobChunk {
            correlation_id: [0x11; 16],
            deadline_unix_ms: 1_700_000_000_000,
            owner_id: 42,
            tenant_id: None,
            command_id: Some("cmd-chunk".to_owned()),
            schema_id: 3,
            payload: vec![0x33; length],
            stream_id: [0x22; 16],
            chunk_index: 2,
            final_chunk: true,
            total_payload_bytes: length as u64,
        };
        let mut owned_wire = Vec::new();
        let owned_n = write_frame(&mut owned_wire, &Message::BlobChunk(chunk.clone())).unwrap();

        let mut borrowed_wire = Vec::new();
        let borrowed_n =
            write_blob_chunk_frame(&mut borrowed_wire, &chunk.as_ref(), &mut scratch).unwrap();
        assert_eq!(owned_n, borrowed_n);
        assert_eq!(owned_wire, borrowed_wire);
        let decoded = read_frame(&mut borrowed_wire.as_slice()).unwrap();
        assert_eq!(decoded, Message::BlobChunk(chunk));
    }
}

#[test]
fn normalize_hybrid_index_query_trims_and_clamps_on_utf8_boundaries() {
    assert_eq!(normalize_hybrid_index_query(""), "");
    assert_eq!(normalize_hybrid_index_query("   \n\t  "), "");

    let exact = "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS);
    let padded = format!("  \n{exact}\t  ");
    assert_eq!(normalize_hybrid_index_query(&padded), exact);

    let cjk = format!("  {}  ", "中".repeat(10_000));
    let normalized_cjk = normalize_hybrid_index_query(&cjk);
    assert_eq!(normalized_cjk.chars().count(), HYBRID_INDEX_MAX_QUERY_CHARS);
    assert_eq!(normalized_cjk, "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));

    let emoji = "🦀".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 50);
    let normalized_emoji = normalize_hybrid_index_query(&emoji);
    assert_eq!(
        normalized_emoji.chars().count(),
        HYBRID_INDEX_MAX_QUERY_CHARS
    );
    assert_eq!(normalized_emoji, "🦀".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));

    let trailing_ws_at_cut = format!("{}   tail", "x".repeat(HYBRID_INDEX_MAX_QUERY_CHARS - 2));
    let normalized_ws = normalize_hybrid_index_query(&trailing_ws_at_cut);
    assert_eq!(normalized_ws, "x".repeat(HYBRID_INDEX_MAX_QUERY_CHARS - 2));

    let mixed_cjk = format!("请帮我 {}", "文".repeat(5_000));
    let normalized_mixed = normalize_hybrid_index_query(&mixed_cjk);
    assert_eq!(
        normalized_mixed.chars().count(),
        HYBRID_INDEX_MAX_QUERY_CHARS
    );
    assert!(normalized_mixed.starts_with("请帮我 "));
}
