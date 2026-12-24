#[test]
fn carried_recovery_hash_matches_every_block_size_after_reusing_storage() {
    let mut lookup = CarriedRecoveryLookup::default();
    for len in [
        0,
        1,
        1024 - BlockId::DOMAIN.len(),
        1024,
        4096,
        crate::transaction::MAX_CARRIED_PAYLOAD_BYTES,
        9,
        0,
    ] {
        let payload: Vec<_> = (0..len).map(|i| i as u8).collect();
        assert_eq!(lookup.carried_id(&payload), BlockId::for_payload(&payload));
    }
}

struct PausingHistoryReader {
    inner: Arc<dyn VfsPositionedReader>,
    entered: std::sync::mpsc::Sender<()>,
    release: Arc<(Mutex<bool>, Condvar)>,
}
impl VfsPositionedReader for PausingHistoryReader {
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.entered
            .send(())
            .map_err(|_| io::Error::other("read probe receiver closed"))?;
        let (lock, wake) = &*self.release;
        let mut released = lock.lock().unwrap();
        while !*released {
            let (next, result) = wake.wait_timeout(released, Duration::from_secs(5)).unwrap();
            released = next;
            if result.timed_out() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "read probe release elapsed",
                ));
            }
        }
        self.inner.read_exact_at(offset, bytes)
    }
}

#[cfg(unix)]
#[test]
fn same_history_source_allows_two_actual_reads_before_either_completes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(BlockStore::initialize(directory.path()).unwrap());
    let mut source = vec![17; 4096];
    source.extend_from_slice(&vec![29; 4096]);
    let source_id = store.put(&source).unwrap();
    let original = store
        .open_history_source(source_id, source.len() as u32)
        .unwrap();
    let crate::vfs::SharedReadFile::Positioned(reader) = &original.file else {
        panic!("plain Unix source must use positioned reads")
    };
    let (entered, receive) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    // Ordinary open checked framing. Pause only the real read operation;
    // cache/source witnesses and per-payload content checks still run.
    let handle = Arc::new(HistorySourceHandle {
        source_bytes: source.len() as u32,
        file: crate::vfs::SharedReadFile::Positioned(Arc::new(PausingHistoryReader {
            inner: Arc::clone(reader),
            entered,
            release: Arc::clone(&release),
        })),
        encoding: HistorySourceEncoding::Raw,
    });
    store
        .history_source_handles
        .lock()
        .unwrap()
        .entries
        .insert(source_id, (handle, 0));
    let workers = [17, 29]
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                let expected = vec![value; 4096];
                let location = crate::history_payload::PayloadLocation {
                    source: source_id,
                    source_bytes: 8192,
                    offset: (index * 4096) as u32,
                    length: 4096,
                };
                let read =
                    store.read_history_location(BlockId::for_payload(&expected), location)?;
                assert_eq!(read, expected);
                Ok::<_, io::Error>(())
            })
        })
        .collect::<Vec<_>>();
    let first = receive.recv_timeout(Duration::from_secs(2));
    let second = receive.recv_timeout(Duration::from_secs(2));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    for worker in workers {
        worker.join().unwrap().unwrap();
    }
    assert!(
        first.is_ok() && second.is_ok(),
        "both reads must enter I/O without serial source ownership"
    );
}

#[test]
fn history_slice_hash_matches_block_identity_at_chunk_edges() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let source: Vec<_> = (0..V2_CHUNK_BYTES * 2).map(|n| (n % 251) as u8).collect();
    let source_id = store.put_loose(&source).unwrap();
    for length in [0, 1, 4096 - BlockId::DOMAIN.len(), 4096, V2_CHUNK_BYTES + 1] {
        let offset = V2_CHUNK_BYTES - 1;
        let expected = &source[offset..offset + length];
        let location = crate::history_payload::PayloadLocation {
            source: source_id,
            source_bytes: source.len() as u32,
            offset: offset as u32,
            length: length as u32,
        };
        let id = BlockId::for_payload(expected);
        assert_eq!(store.read_history_location(id, location).unwrap(), expected);
        let mut bad = id;
        bad.0[31] ^= 1;
        assert_eq!(
            store
                .read_history_location(bad, location)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn scan_batches_only_verified_siblings_in_frames_already_being_read() {
    use crate::history_payload::{Catalog, PayloadLocation, RoutingRoot};
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let source: Vec<_> = (0..V2_CHUNK_BYTES * 2).map(|n| (n % 251) as u8).collect();
    let source_id = store.put_loose(&source).unwrap();
    let offsets = [0, 4096, 8192, V2_CHUNK_BYTES - 1, V2_CHUNK_BYTES + 1];
    let ids = offsets.map(|offset| BlockId::for_payload(&source[offset..offset + 4096]));
    let mut entries = BTreeMap::new();
    for (id, offset) in ids.into_iter().zip(offsets) {
        entries.insert(
            id,
            PayloadLocation {
                source: source_id,
                source_bytes: source.len() as u32,
                offset: offset as u32,
                length: 4096,
            },
        );
    }
    let bad_id = BlockId([0; 32]);
    entries.insert(bad_id, entries[&ids[2]]);
    let sources = BTreeSet::from([source_id]);
    let root = RoutingRoot::default()
        .append(&store, &entries, &sources)
        .unwrap();
    *store.history_payloads.write().unwrap() = Some(Arc::new(Catalog { root, sources }));
    let siblings = [ids[1], ids[2], ids[3], ids[4], bad_id];
    // Until the first ordinary read verifies the routing page there is
    // nothing to batch. Discovery alone must never fetch a routing page.
    assert!(store.history_batch(siblings).is_empty());
    store.get_shared(ids[0]).unwrap();
    let bad_batch = store.history_batch(siblings);
    assert_eq!(
        store
            .get_shared_scan(bad_id, &bad_batch)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(!store.cache_contains_for_test(ids[2]));
    let batch = store.history_batch(siblings);
    assert!(!batch.is_empty());
    assert_eq!(
        *store.get_shared_scan(ids[1], &batch).unwrap(),
        source[4096..8192]
    );
    assert!(store.cache_contains_for_test(ids[2]));
    assert!(!store.cache_contains_for_test(ids[3]));
    assert!(!store.cache_contains_for_test(ids[4]));
    assert!(!store.cache_contains_for_test(bad_id));
    assert_eq!(*store.get_shared(ids[2]).unwrap(), source[8192..12288]);
    assert_eq!(
        store.get_shared(bad_id).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    // A warmed chunk must not be used for siblings after its source changed.
    for id in siblings {
        store.evict_cached_block(id);
    }
    store.get_shared(ids[2]).unwrap();
    store.evict_cached_block(ids[2]);
    let batch = store.history_batch(siblings);
    let path = store.path(source_id);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[V2_HEADER_BYTES + 1] ^= 1;
    std::fs::write(path, bytes).unwrap();
    assert_eq!(
        store.get_shared_scan(ids[1], &batch).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(!store.cache_contains_for_test(ids[2]));
}

#[test]
fn interleaved_history_chunks_share_the_byte_budget_and_recheck_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let source: Vec<_> = (0..V2_CHUNK_BYTES * 3).map(|n| (n % 251) as u8).collect();
    let source_id = store.put_loose(&source).unwrap();
    let path = store.path(source_id);
    let location = |offset| crate::history_payload::PayloadLocation {
        source: source_id,
        source_bytes: source.len() as u32,
        offset,
        length: 4096,
    };
    let read = |offset: usize| {
        let expected = &source[offset..offset + 4096];
        store.read_history_location(BlockId::for_payload(expected), location(offset as u32))
    };
    let first_chunk = || {
        store
            .cache
            .read()
            .unwrap()
            .get_key(BlockCacheKey::HistoryChunk {
                source: source_id,
                source_bytes: source.len() as u32,
                index: 0,
            })
    };
    let id = BlockId::for_payload(&source[..4096]);
    let traversal = store
        .read_history_location_for(id, location(0), HistoryRead::Uncached)
        .unwrap();
    assert_eq!(traversal, source[..4096]);
    assert!(first_chunk().is_none());
    assert_eq!(read(0).unwrap(), source[..4096]);
    let first = first_chunk().unwrap();
    assert!(store.cache.read().unwrap().peek_shared(source_id).is_none());
    for offset in [V2_CHUNK_BYTES * 2, V2_CHUNK_BYTES - 71, 4096] {
        assert_eq!(read(offset).unwrap(), source[offset..offset + 4096]);
    }
    assert!(Arc::ptr_eq(&first, &first_chunk().unwrap()));
    assert!(store.cache.read().unwrap().resident_bytes >= 3 * V2_CHUNK_BYTES);
    store
        .set_cache_capacity_bytes(cache_charge(&first))
        .unwrap();
    assert!(store.cache.read().unwrap().resident_bytes <= cache_charge(&first));
    assert_eq!(read(0).unwrap(), source[..4096]);
    assert!(first_chunk().is_some());
    store
        .set_cache_capacity_bytes(DEFAULT_BLOCK_CACHE_BYTES)
        .unwrap();
    let clean = std::fs::read(&path).unwrap();
    let mut corrupted = clean.clone();
    corrupted[V2_HEADER_BYTES + 1] ^= 1;
    std::fs::write(&path, &corrupted).unwrap();
    assert_eq!(read(0).unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(first_chunk().is_none());
    std::fs::write(&path, &clean).unwrap();
    assert_eq!(read(0).unwrap(), source[..4096]);
    assert_eq!(
        store
            .read_history_location(BlockId([0; 32]), location(0))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(first_chunk().is_none());
    assert_eq!(read(0).unwrap(), source[..4096]);
    std::fs::write(&path, &clean[..V2_HEADER_BYTES]).unwrap();
    assert_eq!(read(0).unwrap_err().kind(), io::ErrorKind::InvalidData);
    std::fs::write(&path, &clean).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    assert_eq!(read(0).unwrap(), source[..4096]);
    assert!(first_chunk().is_none());
    assert_eq!(store.cache.read().unwrap().resident_bytes, 0);
}

#[test]
fn loose_encoding_preserves_every_frame_and_falls_back_on_expansion() {
    // Exercise a full incompressible frame, a compressible one and a short
    // tail. The first frame may expand even when the block as a whole wins.
    let mut noise = vec![0; V2_CHUNK_BYTES];
    blake3::Hasher::new().finalize_xof().fill(&mut noise);
    let mut mixed = noise.clone();
    mixed.resize(V2_CHUNK_BYTES * 2, 0);
    mixed.extend_from_slice(b"partial frame");
    for (payload, version) in [(&mixed, COMPRESSED_BLOCK_VERSION), (&noise, FORMAT_VERSION)] {
        let id = BlockId::for_payload(payload);
        let mut expected = MAGIC.to_vec();
        expected.extend_from_slice(&version.to_le_bytes());
        expected.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        if version == FORMAT_VERSION {
            expected.extend_from_slice(payload);
        } else {
            let count = payload.len().div_ceil(V2_CHUNK_BYTES);
            expected.extend_from_slice(&(count as u32).to_le_bytes());
            let mut ends = Vec::new();
            let mut encoder = zstd::bulk::Compressor::new(1).unwrap();
            for frame in payload.chunks(V2_CHUNK_BYTES) {
                expected.extend_from_slice(&encoder.compress(frame).unwrap());
                ends.push((expected.len() - V2_HEADER_BYTES) as u32);
            }
            for end in ends {
                expected.extend_from_slice(&end.to_le_bytes());
            }
        }
        expected.extend_from_slice(&crc32c::crc32c(&expected).to_le_bytes());
        expected.extend_from_slice(&id.0);
        assert_eq!(encoded_block(id, payload).unwrap(), expected);
    }
}

#[test]
fn seekable_v2_loose_block_compresses_history_source_and_supports_random_access() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let mut source = Vec::with_capacity(200 * 1024);
    source.extend_from_slice(b"TDBHIS01");
    let chunk_pattern = b"{\"role\":\"assistant\",\"content\":\"structured agent transcript turn with repeated metadata keys\"}\n";
    while source.len() < 200 * 1024 {
        let take = (200 * 1024 - source.len()).min(chunk_pattern.len());
        source.extend_from_slice(&chunk_pattern[..take]);
    }
    let source_len = source.len() as u32;
    let source_id = store.put_loose(&source).unwrap();
    let path = store.path(source_id);
    let on_disk_len = std::fs::metadata(&path).unwrap().len();
    assert!(
        on_disk_len < (source.len() as u64) / 4,
        "expected >=4x compression on seekable v2 history block, got {on_disk_len} vs {}",
        source.len()
    );

    // Cold reopen verifies full-block v2 decode and CRC32C + BlockId checks.
    let reopened = BlockStore::open(directory.path()).unwrap();
    assert_eq!(reopened.get(source_id).unwrap(), source);

    // Random-access slices: single chunk, cross-boundary, multi-chunk, and final partial chunk.
    let slices: &[(u32, u32)] = &[
        (16, 4096),
        (65_000, 2_048),
        (60_000, 75_000),
        (source_len - 4_096, 4_096),
    ];
    for &(offset, length) in slices {
        let expected = &source[offset as usize..(offset + length) as usize];
        let loc = crate::history_payload::PayloadLocation {
            source: source_id,
            source_bytes: source_len,
            offset,
            length,
        };
        let actual = reopened
            .read_history_location(BlockId::for_payload(expected), loc)
            .unwrap();
        assert_eq!(actual, expected);
    }
    assert_eq!(
        reopened
            .history_source_handles
            .lock()
            .unwrap()
            .entries
            .len(),
        1,
        "history source handle should be reused across slices"
    );

    // Corrupting a compressed byte fails closed on both whole-block and slice reads.
    let mut corrupted = std::fs::read(&path).unwrap();
    corrupted[V2_HEADER_BYTES + 2] ^= 0x5a;
    std::fs::write(&path, &corrupted).unwrap();
    let loc0 = crate::history_payload::PayloadLocation {
        source: source_id,
        source_bytes: source_len,
        offset: 16,
        length: 4096,
    };
    let err = reopened
        .read_history_location(BlockId::for_payload(&source[16..4112]), loc0)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        reopened
            .history_source_handles
            .lock()
            .unwrap()
            .entries
            .is_empty(),
        "corrupted handle must be evicted on read failure"
    );
    let cold = BlockStore::open(directory.path()).unwrap();
    assert_eq!(
        cold.get(source_id).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    // Truncating the v2 file fails closed on both open_history_source and whole-block read.
    std::fs::write(&path, &corrupted[..V2_HEADER_BYTES + 8]).unwrap();
    assert_eq!(
        cold.open_history_source(source_id, source_len)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        cold.get(source_id).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn positioned_source_read_fault_corruption_and_truncation_fail_closed() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let store = BlockStore::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let payload = vec![19; 4096];
    let source_id = store.put(&payload).unwrap();
    let location = crate::history_payload::PayloadLocation {
        source: source_id,
        source_bytes: 4096,
        offset: 0,
        length: 4096,
    };
    let id = BlockId::for_payload(&payload);
    assert_eq!(store.read_history_location(id, location).unwrap(), payload);
    vfs.arm_fault(Some(FaultRule {
        operation_number: 1,
        action: FaultAction::ErrorBefore(io::ErrorKind::Other),
    }))
    .unwrap();
    assert_eq!(
        store
            .read_history_location(id, location)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Other
    );
    assert!(store
        .history_source_handles
        .lock()
        .unwrap()
        .entries
        .is_empty());
    vfs.arm_fault(None).unwrap();
    assert_eq!(store.read_history_location(id, location).unwrap(), payload);
    let mut file = vfs
        .open(
            &store.path(source_id),
            OpenRequest {
                write: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    file.write_all_at(HEADER_BYTES as u64, &[27]).unwrap();
    assert_eq!(
        store
            .read_history_location(id, location)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(store
        .history_source_handles
        .lock()
        .unwrap()
        .entries
        .is_empty());
    file.write_all_at(HEADER_BYTES as u64, &[19]).unwrap();
    assert_eq!(store.read_history_location(id, location).unwrap(), payload);
    file.set_len(HEADER_BYTES as u64 + 1024).unwrap();
    assert_eq!(
        store
            .read_history_location(id, location)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn staged_byte_counter_tracks_stage_flush_and_retire_exactly() {
    let vfs = Arc::new(crate::vfs::DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let store = BlockStore::initialize_with_vfs(Path::new("/data"), vfs).unwrap();
    let payload_a = b"staged-a".to_vec();
    let payload_b = b"staged-bb".to_vec();
    let (id_a, _) = store.put_deferred(&payload_a).unwrap();
    let (id_b, _) = store.put_deferred(&payload_b).unwrap();
    assert_eq!(
        store.pending_staged_bytes().unwrap(),
        (payload_a.len() + payload_b.len()) as u64
    );
    let mut flush = std::collections::BTreeSet::new();
    flush.insert(id_a);
    store.flush_pending_subset(&flush).unwrap();
    assert_eq!(
        store.pending_staged_bytes().unwrap(),
        payload_b.len() as u64
    );
    let mut retire = std::collections::BTreeSet::new();
    retire.insert(id_b);
    store.retire_staged_payloads(&retire).unwrap();
    assert_eq!(store.pending_staged_bytes().unwrap(), 0);
}

use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation};
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};

const ENTRY: usize = BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES;

fn loose_block_path(data_dir: &Path, id: BlockId) -> PathBuf {
    let hexadecimal = id.to_hex();
    data_dir
        .join("blocks")
        .join(&hexadecimal[..2])
        .join(format!("{hexadecimal}.blk"))
}

/// The guard must not widen or narrow what this engine reads: a v1 store
/// opens and serves its blocks, and the newest writable format (v2) is
/// still accepted.
#[test]
fn an_authority_with_v1_blocks_opens_and_serves_them() {
    let directory = tempfile::tempdir().unwrap();
    let authority = crate::authority::AuthorityDatabase::initialize(directory.path()).unwrap();
    let payload = b"a v1 loose block".to_vec();
    let id = authority.block_store_shared().put(&payload).unwrap();
    drop(authority);
    let path = loose_block_path(directory.path(), id);
    let encoded = std::fs::read(&path).unwrap();
    assert_eq!(
        u32::from_le_bytes(encoded[8..12].try_into().unwrap()),
        FORMAT_VERSION
    );

    let reopened = crate::authority::AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(reopened.read_block_for_test(id).unwrap(), payload);
}

/// A store with a v2 block, opened as an engine that predates the v2
/// format, must answer one typed refusal before any payload is read. The
/// compressed payload is corrupted so a payload read would fail its CRC;
/// the guard's answer can only come from the 16-byte header.
#[test]
fn an_engine_that_predates_the_block_format_refuses_at_open_before_reading_payload() {
    let directory = tempfile::tempdir().unwrap();
    let authority = crate::authority::AuthorityDatabase::initialize(directory.path()).unwrap();
    let payload = vec![b'a'; 128 * 1024];
    let id = authority.block_store_shared().put(&payload).unwrap();
    drop(authority);
    let path = loose_block_path(directory.path(), id);
    let mut encoded = std::fs::read(&path).unwrap();
    assert_eq!(
        u32::from_le_bytes(encoded[8..12].try_into().unwrap()),
        COMPRESSED_BLOCK_VERSION
    );
    encoded[V2_HEADER_BYTES] ^= 0x5a;
    std::fs::write(&path, &encoded).unwrap();

    let error = with_supported_block_version_for_test(1, || {
        crate::authority::AuthorityDatabase::open(directory.path())
    })
    .err()
    .expect("the older engine refuses the v2 store");
    let refusal = unsupported_block_format(&error).expect("typed open refusal");
    assert_eq!(refusal.code(), UnsupportedBlockFormat::CODE);
    assert_eq!(refusal.found_version(), COMPRESSED_BLOCK_VERSION);
    assert_eq!(refusal.supported_version(), 1);
    assert_eq!(refusal.authority(), directory.path());
    assert_eq!(refusal.block_path(), path.as_path());
    let message = error.to_string();
    assert!(message.contains("upgrade the engine"), "{message}");
    assert!(
        message.contains("restore the authority from a backup"),
        "{message}"
    );
}

/// A refused open holds no lease, cache or partial reader: the same
/// authority opens at its real supported version and serves the block.
#[test]
fn a_refused_open_leaves_no_partial_authority_behind() {
    let directory = tempfile::tempdir().unwrap();
    let authority = crate::authority::AuthorityDatabase::initialize(directory.path()).unwrap();
    let payload = vec![b'r'; 128 * 1024];
    let id = authority.block_store_shared().put(&payload).unwrap();
    drop(authority);

    let error = with_supported_block_version_for_test(1, || {
        crate::authority::AuthorityDatabase::open(directory.path())
    })
    .err()
    .expect("the older engine refuses the v2 store");
    assert!(unsupported_block_format(&error).is_some(), "{error}");

    let reopened = crate::authority::AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(reopened.read_block_for_test(id).unwrap(), payload);
}

/// The current engine still refuses a format newer than the one it reads:
/// 1. At open in O(1) when `store-format.v1` records the newer version;
/// 2. At open via header-scan fallback for legacy unmarked stores without
///    `store-format.v1`;
/// 3. At read time with the same typed `UnsupportedBlockFormat` error if a
///    synthetic future `.blk` file bypasses `store-format.v1`.
#[test]
fn the_open_guard_refuses_a_block_format_newer_than_this_engine() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let id = store.put_loose(b"a block from the future").unwrap();
    let path = store.path(id);
    drop(store);
    let future = MAX_SUPPORTED_BLOCK_VERSION + 1;
    let mut encoded = std::fs::read(&path).unwrap();
    encoded[8..12].copy_from_slice(&future.to_le_bytes());
    std::fs::write(&path, &encoded).unwrap();

    // Synthetic future block injected behind an older store-format.v1 is
    // still refused with typed UnsupportedBlockFormat on read.
    let reopened = BlockStore::open(directory.path()).unwrap();
    reopened.set_cache_capacity_bytes(0).unwrap();
    let read_error = reopened.get(id).unwrap_err();
    let read_refusal = unsupported_block_format(&read_error).expect("typed read refusal");
    assert_eq!(read_refusal.found_version(), future);
    assert_eq!(
        read_refusal.supported_version(),
        MAX_SUPPORTED_BLOCK_VERSION
    );
    drop(reopened);

    // When a future engine writes `store-format.v1`, open refuses in O(1).
    let witness = path
        .strip_prefix(directory.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    crate::store_format::write_manifest_for_test(
        directory.path(),
        &RealVfs,
        &crate::store_format::StoreFormatManifest {
            generation: 2,
            max_loose_block_version: future,
            max_segment_version: FORMAT_VERSION,
            witness_block_path: witness,
            witness_segment_path: String::new(),
        },
    )
    .unwrap();
    let error = BlockStore::open(directory.path())
        .err()
        .expect("the current engine refuses a newer format via store-format.v1");
    let refusal = unsupported_block_format(&error).expect("typed open refusal");
    assert_eq!(refusal.found_version(), future);
    assert_eq!(refusal.supported_version(), MAX_SUPPORTED_BLOCK_VERSION);
    assert_eq!(refusal.block_path(), path.as_path());

    // Legacy unmarked store (without store-format.v1) falls back to header
    // scan and refuses at open too.
    std::fs::remove_file(
        directory
            .path()
            .join(crate::store_format::STORE_FORMAT_FILE),
    )
    .unwrap();
    let error = BlockStore::open(directory.path())
        .err()
        .expect("the current engine refuses an unmarked newer format");
    let refusal = unsupported_block_format(&error).expect("typed open refusal");
    assert_eq!(refusal.found_version(), future);
    assert_eq!(refusal.supported_version(), MAX_SUPPORTED_BLOCK_VERSION);
}

/// The scan pays one 16-byte header read per loose block and reads no
/// payload: nine blocks cost exactly nine Open/Read operations.
#[test]
fn the_open_guard_reads_one_header_per_loose_block_and_no_payload() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    let root = Path::new("/data");
    vfs.create_dir(root).unwrap();
    let store = BlockStore::initialize_with_vfs(root, vfs.clone()).unwrap();
    for value in 0..8_u8 {
        store.put(&[value; 40]).unwrap();
    }
    let v2_payload = vec![b'q'; 128 * 1024];
    store.put(&v2_payload).unwrap();
    drop(store);

    let before = vfs.trace().unwrap().len();
    let scanned =
        scan_loose_block_headers(root, vfs.as_ref(), MAX_SUPPORTED_BLOCK_VERSION).unwrap();
    let trace = vfs.trace().unwrap();
    let operations = &trace[before..];
    assert_eq!(scanned, 9);
    assert_eq!(
        operations
            .iter()
            .filter(|op| **op == Operation::Open)
            .count(),
        9
    );
    assert_eq!(
        operations
            .iter()
            .filter(|op| **op == Operation::Read)
            .count(),
        9
    );

    let error = scan_loose_block_headers(root, vfs.as_ref(), 1).unwrap_err();
    assert_eq!(
        unsupported_block_format(&error).unwrap().found_version(),
        COMPRESSED_BLOCK_VERSION
    );
}

/// A shard whose directory overflowed keeps its blocks under
/// `blocks-overflow/<xx>/<yy>/`; the open guard scans those too.
#[test]
fn the_open_guard_scans_overflow_blocks_too() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    let root = Path::new("/data");
    vfs.create_dir(root).unwrap();
    vfs.create_dir(&root.join("blocks")).unwrap();
    let overflow_shard = root.join(OVERFLOW_DIRECTORY).join("ab");
    let overflow_leaf = overflow_shard.join("cd");
    vfs.create_dir(&root.join(OVERFLOW_DIRECTORY)).unwrap();
    vfs.create_dir(&overflow_shard).unwrap();
    vfs.create_dir(&overflow_leaf).unwrap();
    let name = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899.blk";
    let path = overflow_leaf.join(name);
    let mut file = vfs
        .open(
            &path,
            OpenRequest {
                write: true,
                create_new: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    let mut header = [0_u8; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&COMPRESSED_BLOCK_VERSION.to_le_bytes());
    file.write_all_at(0, &header).unwrap();
    drop(file);

    let error = scan_loose_block_headers(root, vfs.as_ref(), 1).unwrap_err();
    let refusal = unsupported_block_format(&error).expect("typed overflow refusal");
    assert_eq!(refusal.found_version(), COMPRESSED_BLOCK_VERSION);
    assert_eq!(refusal.block_path(), path.as_path());
}

fn numbered_id(value: u64) -> BlockId {
    let mut id = [0_u8; 32];
    id[..8].copy_from_slice(&value.to_le_bytes());
    BlockId(id)
}

#[test]
fn verified_payload_cache_hits_keep_metadata_constant_and_preserve_clock_recency() {
    let first = BlockId::for_payload(b"aaaa");
    let second = BlockId::for_payload(b"bbbb");
    let third = BlockId::for_payload(b"cccc");
    let mut cache = BlockPayloadCache::new(2 * (4 + ENTRY));
    cache.insert(first, b"aaaa");
    cache.insert(second, b"bbbb");
    for _ in 0..100_000 {
        assert_eq!(cache.get(first).unwrap().as_slice(), b"aaaa");
    }
    assert_eq!(cache.clock.len(), 2, "hits never allocate recency metadata");
    cache.insert(third, b"cccc");
    assert!(cache.get(second).is_none());
    assert_eq!(cache.get(first).unwrap().as_slice(), b"aaaa");
    cache.set_capacity_bytes(4 + ENTRY);
    assert!(cache.get(third).is_none());
    assert_eq!(cache.get(first).unwrap().as_slice(), b"aaaa");
    cache.remove(first);
    assert!(cache.get(first).is_none());
    assert_eq!(cache.resident_bytes, 0);
    assert_eq!(cache.len(), 0);
}

#[test]
fn payload_cache_metadata_is_bounded_even_without_payload_bytes() {
    // Cache policy is independent of content verification, which belongs
    // to the caller. Zero-byte entries are bounded by the per-entry charge.
    let mut cache = BlockPayloadCache::new(100 * ENTRY);
    for value in 0..1_000 {
        cache.insert_shared(numbered_id(value), Arc::new(Vec::new()));
    }
    assert_eq!(cache.len(), 100);
    assert_eq!(cache.resident_bytes, 100 * ENTRY);
    assert_eq!(
        cache.clock.len(),
        100,
        "evicted entries are dropped from the clock ring"
    );
    assert!(cache.get(numbered_id(899)).is_none());
    assert!(cache.get(numbered_id(900)).is_some());
    cache.set_capacity_bytes(0);
    assert_eq!(cache.entries.capacity(), 0);
    assert_eq!(cache.clock.capacity(), 0);
    cache.insert(BlockId([7; 32]), b"");
    cache.insert_shared(BlockId([8; 32]), Arc::new(Vec::new()));
    assert_eq!(cache.len(), 0);
    assert!(cache.clock.is_empty());
}

#[test]
fn shared_payload_cache_charges_capacity_and_releases_evicted_handles() {
    let mut payload = Vec::with_capacity(1024);
    payload.extend_from_slice(b"short");
    let id = BlockId::for_payload(&payload);
    let payload = Arc::new(payload);
    let mut cache = BlockPayloadCache::new(1024);
    cache.insert_shared(id, Arc::clone(&payload));
    assert!(
        cache.get(id).is_none(),
        "allocated capacity plus overhead exceeds the budget"
    );
    assert_eq!(Arc::strong_count(&payload), 1);
    cache.set_capacity_bytes(payload.capacity() + ENTRY);
    cache.insert_shared(id, Arc::clone(&payload));
    assert_eq!(cache.resident_bytes, payload.capacity() + ENTRY);
    assert_eq!(Arc::strong_count(&payload), 2);
    cache.insert(BlockId::for_payload(b"x"), b"x");
    assert!(cache.get(id).is_none());
    assert_eq!(Arc::strong_count(&payload), 1);
    assert_eq!(cache.resident_bytes, 1 + ENTRY);
}

#[test]
fn byte_budget_admits_small_blocks_beyond_the_former_count_cap() {
    // 2026-10-27: live loose blocks were p50 2,120 B, and the former
    // 65,536-entry cap held ~1-2% of an 11.5 GB budget.
    let blocks = 200_000_u64;
    let mut cache = BlockPayloadCache::new(blocks as usize * (64 + ENTRY));
    for value in 0..blocks {
        cache.insert_shared(numbered_id(value), Arc::new(vec![0_u8; 64]));
    }
    assert_eq!(cache.len(), blocks as usize);
    assert!(
        cache.get(numbered_id(0)).is_some(),
        "the oldest small block is still resident"
    );
    cache.insert_shared(numbered_id(blocks), Arc::new(vec![0_u8; 64]));
    assert!(
        cache.get(numbered_id(1)).is_none(),
        "the byte budget evicts the least recent unreferenced block"
    );
    assert_eq!(cache.resident_bytes, blocks as usize * (64 + ENTRY));
}

#[test]
fn payload_cache_matches_a_reference_clock_under_mixed_operations() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let capacity = 6 * (48 + ENTRY);
    let mut cache = BlockPayloadCache::new(capacity);
    // Reference CLOCK model: ring of (id, length, referenced) with exact byte accounting.
    let mut ring: VecDeque<(BlockId, usize, bool)> = VecDeque::new();
    let charge = |length: usize| length + ENTRY;
    let ring_bytes = |ring: &VecDeque<(BlockId, usize, bool)>| -> usize {
        ring.iter().map(|(_, len, _)| charge(*len)).sum()
    };
    let evict_one_model = |ring: &mut VecDeque<(BlockId, usize, bool)>| {
        while let Some((id, len, hot)) = ring.pop_front() {
            if hot {
                ring.push_back((id, len, false));
            } else {
                break;
            }
        }
    };
    for _ in 0..20_000 {
        let id = numbered_id(next() % 24);
        match next() % 5 {
            0 | 1 => {
                let length = (next() % 96) as usize;
                cache.insert_shared(id, Arc::new(vec![1_u8; length]));
                if charge(length) <= capacity {
                    if let Some(entry) = ring.iter_mut().find(|(existing, _, _)| *existing == id) {
                        entry.1 = length;
                        entry.2 = true;
                    } else {
                        while !ring.is_empty() && ring_bytes(&ring) + charge(length) > capacity {
                            evict_one_model(&mut ring);
                        }
                        ring.push_back((id, length, false));
                    }
                    while ring_bytes(&ring) > capacity {
                        evict_one_model(&mut ring);
                    }
                }
            }
            2 => {
                let hit = cache.get(id).map(|payload| payload.len());
                let entry = ring.iter_mut().find(|(existing, _, _)| *existing == id);
                assert_eq!(hit, entry.as_ref().map(|(_, len, _)| *len));
                if let Some((_, _, hot)) = entry {
                    *hot = true;
                }
            }
            3 => {
                let peeked = cache.peek_shared(id).map(|payload| payload.len());
                assert_eq!(
                    peeked,
                    ring.iter()
                        .find(|(existing, _, _)| *existing == id)
                        .map(|(_, bytes, _)| *bytes)
                );
            }
            _ => {
                cache.remove(id);
                ring.retain(|(existing, _, _)| *existing != id);
            }
        }
        assert_eq!(cache.len(), ring.len());
        assert_eq!(cache.resident_bytes, ring_bytes(&ring));
        assert!(cache.resident_bytes <= capacity);
        assert!(cache.clock.len() <= cache.entries.len().saturating_mul(2) + 1);
    }
}

#[test]
fn catalog_addition_keeps_cached_payloads_but_dropping_a_segment_clears_them() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let segments = store.payload_segment_store().unwrap();
    let mut references = Vec::new();
    let mut ids = Vec::new();
    for index in 0..2_u8 {
        let payload = format!("catalog-cache-{index}").into_bytes();
        let id = BlockId::for_payload(&payload);
        let segment = segments
            .create(Uuid::from_bytes([index + 60; 16]), vec![id], |_| {
                Ok(payload.clone())
            })
            .unwrap();
        references.push(
            PayloadSegmentReference::new(
                segment.metadata(),
                segment.first_block_id(),
                segment.last_block_id(),
            )
            .unwrap(),
        );
        ids.push(id);
    }
    store
        .install_payload_manifest(PayloadManifest::new(vec![references[0]]).unwrap())
        .unwrap();
    store.get(ids[0]).unwrap();
    let cached = |store: &BlockStore| store.cache.read().unwrap().peek_shared(ids[0]).is_some();
    assert!(cached(&store));
    store
        .install_payload_manifest(PayloadManifest::new(vec![references[0], references[1]]).unwrap())
        .unwrap();
    assert!(
        cached(&store),
        "a pure catalog addition keeps verified payloads warm"
    );
    store
        .install_payload_manifest(PayloadManifest::new(vec![references[1]]).unwrap())
        .unwrap();
    assert!(
        !cached(&store),
        "a dropped segment may have held the last durable copy dedup would trust"
    );
}

/// A full catalog adopts each background pack by merging it into an
/// existing segment, which the replacement catalog drops. Every block of
/// the dropped segment lives on in the merged one, so clearing the whole
/// payload cache on that drop (2026-10-28: once per adoption) only forced
/// cold reads. A block whose last catalogued copy really is dropped still
/// leaves the cache and stops proving existence to dedup.
#[test]
fn dropping_a_segment_evicts_only_payloads_without_a_surviving_added_copy() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let segments = store.payload_segment_store().unwrap();
    let payload = |name: &str| name.as_bytes().to_vec();
    let make = |seed: u8, names: &[&str]| {
        let payloads: std::collections::BTreeMap<BlockId, Vec<u8>> = names
            .iter()
            .map(|name| (BlockId::for_payload(name.as_bytes()), payload(name)))
            .collect();
        let segment = segments
            .create(
                Uuid::from_bytes([seed; 16]),
                payloads.keys().copied().collect(),
                |id| Ok(payloads[&id].clone()),
            )
            .unwrap();
        PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )
        .unwrap()
    };
    let merged_away = make(81, &["re-homed", "retired"]);
    let untouched = make(82, &["untouched"]);
    let merged = make(83, &["re-homed", "incoming"]);
    store
        .install_payload_manifest(PayloadManifest::new(vec![merged_away, untouched]).unwrap())
        .unwrap();
    for name in ["re-homed", "retired", "untouched"] {
        assert_eq!(
            store.get(BlockId::for_payload(name.as_bytes())).unwrap(),
            payload(name)
        );
    }
    store
        .install_payload_manifest(PayloadManifest::new(vec![merged, untouched]).unwrap())
        .unwrap();
    let cached = |name: &str| {
        store
            .cache
            .read()
            .unwrap()
            .peek_shared(BlockId::for_payload(name.as_bytes()))
            .is_some()
    };
    assert!(
        cached("re-homed"),
        "a block the added segment holds stays warm across the drop"
    );
    assert!(
        cached("untouched"),
        "blocks of unchanged segments stay warm"
    );
    assert!(
        !cached("retired"),
        "a block whose last catalogued copy was dropped leaves the cache"
    );
    assert_eq!(
        store.put_deferred(b"retired").unwrap(),
        (BlockId::for_payload(b"retired"), true),
        "dedup must restage content whose only copy was dropped"
    );
    assert_eq!(
        store.put_deferred(b"re-homed").unwrap(),
        (BlockId::for_payload(b"re-homed"), false)
    );
}

/// Builds `segments` catalogued segments whose content IDs, like every
/// production pack/merge output, span the whole ID space, so neither the
/// first/last range nor 16-bit prefix routing can exclude any of them.
/// Returns one probe ID per segment, ordered by segment.
fn full_range_catalog(
    store: &BlockStore,
    segments: usize,
    blocks: usize,
) -> (Vec<PayloadSegmentReference>, Vec<BlockId>) {
    let segment_store = store.payload_segment_store().unwrap();
    let mut references = Vec::with_capacity(segments);
    let mut probes = Vec::with_capacity(segments);
    for segment_number in 0..segments {
        let payloads: std::collections::BTreeMap<BlockId, Vec<u8>> = (0..blocks)
            .map(|block_number| {
                let bytes = format!("catalog-{segment_number}-{block_number}").into_bytes();
                (BlockId::for_payload(&bytes), bytes)
            })
            .collect();
        let mut segment_id = [0xc5_u8; 16];
        segment_id[..8].copy_from_slice(&(segment_number as u64).to_be_bytes());
        let segment = segment_store
            .create(
                Uuid::from_bytes(segment_id),
                payloads.keys().copied().collect(),
                |id| Ok(payloads[&id].clone()),
            )
            .unwrap();
        references.push(
            PayloadSegmentReference::new(
                segment.metadata(),
                segment.first_block_id(),
                segment.last_block_id(),
            )
            .unwrap(),
        );
        probes.push(*payloads.keys().nth(blocks / 2).unwrap());
    }
    (references, probes)
}

/// Production shape on 2026-10-28: a full catalog of full-range segments
/// and an index/filter budget that holds the membership filters of only
/// part of it. A cold packed read verified the index of every candidate
/// segment without a retained filter, so one miss read gigabytes of
/// indexes. Retained negative filters for the whole installed catalog keep
/// a cold read to its owning segment plus rare filter false positives.
#[test]
fn cold_packed_reads_verify_a_bounded_number_of_segment_indexes() {
    const SEGMENTS: usize = 128;
    const BLOCKS: usize = 512;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    // 512 blocks x 16 bits = 1 KiB per filter: a 128 KiB index/filter
    // budget keeps the filters of 32 of the 128 segments under the
    // previous one-quarter membership share.
    store.set_segment_index_cache_bytes(128 * 1024).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    let reads = |vfs: &DeterministicVfs| {
        vfs.trace()
            .unwrap()
            .iter()
            .filter(|operation| **operation == Operation::Read)
            .count()
    };
    let before = reads(&vfs);
    for id in &probes {
        assert!(store.get(*id).unwrap().starts_with(b"catalog-"));
    }
    let per_cold_read = (reads(&vfs) - before) as f64 / probes.len() as f64;
    // One owning segment costs three framing reads plus the payload read.
    assert!(
        per_cold_read <= 8.0,
        "cold packed read verified {per_cold_read:.1} reads per block across {SEGMENTS} segments"
    );
}

/// Production shape on 2026-10-30: the routing share of the index budget
/// indexes a few dozen of 4,091 full-range segments, and every catalog
/// publication re-verified the index of each remaining segment only to
/// recompute a route that still could not fit (about 5.4 GB per install).
#[test]
fn catalog_install_reads_only_segments_whose_route_is_unknown() {
    const SEGMENTS: usize = 48;
    const BLOCKS: usize = 512;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (mut references, probes) = full_range_catalog(&store, SEGMENTS + 1, BLOCKS);
    let added = references.pop().unwrap();
    // About 510 distinct prefixes per segment cost ~128 KiB of route budget:
    // a 2 MiB index budget routes two segments and leaves the 256-byte
    // minimum for every other one, which therefore stays fallback.
    store
        .set_segment_index_cache_bytes(2 * 1024 * 1024)
        .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    let reads = |vfs: &DeterministicVfs| {
        vfs.trace()
            .unwrap()
            .iter()
            .filter(|operation| **operation == Operation::Read)
            .count()
    };
    let before = reads(&vfs);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    assert_eq!(
        reads(&vfs) - before,
        0,
        "an unchanged catalog re-read segment indexes"
    );
    references.push(added);
    let before = reads(&vfs);
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    // Header, trailer and index of the one added segment.
    assert_eq!(
        reads(&vfs) - before,
        3,
        "a one-segment publication re-read other segment indexes"
    );
    assert!(
        store.filter_covers_installed_catalog(&store.packed_filter.read().unwrap()),
        "the same index read covers the packed filter"
    );
    for id in &probes {
        assert!(store.get(*id).unwrap().starts_with(b"catalog-"));
    }
}

/// A negative filter answer is exact only for its own publication. Loose
/// compaction packs a block, installs the catalog, then removes the loose
/// file; a lookup whose negative answer predates that install and whose
/// loose probe follows the removal must still find the packed block.
#[test]
fn negative_answer_rechecks_a_catalog_published_after_it() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (mut catalog, _) = full_range_catalog(&store, 4, 16);
    store
        .install_payload_manifest(PayloadManifest::new(catalog.clone()).unwrap())
        .unwrap();
    let payload = b"loose until compaction packs it".to_vec();
    let id = store.put(&payload).unwrap();
    let excluded_at = store.packed_filter_excludes(id).unwrap();
    assert!(
        excluded_at.is_some(),
        "a covering filter excludes a loose block"
    );
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(catalog_segment_id(9), vec![id], |_| Ok(payload.clone()))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store.verify_payload_segment(&reference).unwrap();
    catalog.push(reference);
    store
        .install_payload_manifest(PayloadManifest::new(catalog).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    assert_eq!(
        store.get_loose_after_catalog(id, excluded_at).unwrap(),
        payload
    );
    // Under an unchanged catalog the answer stays exact and touches no segment.
    let missing = BlockId::for_payload(b"never written");
    let current = store.packed_filter_excludes(missing).unwrap();
    assert!(current.is_some());
    crate::payload_segment::read_path_counters::take();
    assert_eq!(
        store
            .get_loose_after_catalog(missing, current)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(crate::payload_segment::read_path_counters::take().0, 0);
}

type RaceHook = Box<dyn FnOnce() + Send>;

/// Runs a hook right before the next stat or open of one armed path: an
/// online-GC hold that publishes or unlinks between two steps of a reader
/// or writer running off the authority mutex.
struct LooseRaceVfs {
    inner: DeterministicVfs,
    before_metadata: Mutex<Option<(PathBuf, RaceHook)>>,
    before_open: Mutex<Option<(PathBuf, RaceHook)>>,
}

impl LooseRaceVfs {
    fn new() -> Arc<Self> {
        let inner = DeterministicVfs::new(None);
        inner.create_dir(Path::new("/data")).unwrap();
        inner.sync_directory(Path::new("/")).unwrap();
        Arc::new(Self {
            inner,
            before_metadata: Mutex::new(None),
            before_open: Mutex::new(None),
        })
    }

    fn arm_before_metadata(&self, path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        *self.before_metadata.lock().unwrap() = Some((path, Box::new(hook)));
    }

    fn arm_before_open(&self, path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        *self.before_open.lock().unwrap() = Some((path, Box::new(hook)));
    }

    /// The unlink of an online-GC hold right before the next open of `path`.
    fn unlink_before_open(&self, path: PathBuf) {
        let inner = self.inner.clone();
        self.arm_before_open(path.clone(), move || inner.remove_file(&path).unwrap());
    }

    fn fire(armed: &Mutex<Option<(PathBuf, RaceHook)>>, path: &Path) {
        let hook = {
            let mut armed = armed.lock().unwrap();
            match armed.take() {
                Some((armed_path, hook)) if armed_path == path => Some(hook),
                other => {
                    *armed = other;
                    None
                }
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

impl Vfs for LooseRaceVfs {
    fn supports_buffered_wal_writes(&self) -> bool {
        self.inner.supports_buffered_wal_writes()
    }
    fn filesystem_capacity(&self, path: &Path) -> io::Result<crate::vfs::FilesystemCapacity> {
        self.inner.filesystem_capacity(path)
    }
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        Self::fire(&self.before_open, path);
        self.inner.open(path, request)
    }
    fn open_positioned_reader(
        &self,
        path: &Path,
    ) -> io::Result<Option<Arc<dyn VfsPositionedReader>>> {
        self.inner.open_positioned_reader(path)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }
    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        self.inner.rename(source, destination)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        Self::fire(&self.before_metadata, path);
        self.inner.metadata(path)
    }
    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_directory(path)
    }
    fn read_directory_entries(&self, path: &Path) -> io::Result<Vec<crate::vfs::DirectoryEntry>> {
        self.inner.read_directory_entries(path)
    }
    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum: usize,
    ) -> io::Result<crate::vfs::BoundedDirectoryEntries> {
        self.inner.read_directory_bounded(path, maximum)
    }
    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        prefix: &str,
        maximum: usize,
        matches: usize,
    ) -> io::Result<crate::vfs::BoundedDirectoryMatches> {
        self.inner
            .match_directory_prefix_bounded(path, prefix, maximum, matches)
    }
    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_directory(path)
    }
}

/// A store whose every read reaches the disk paths under test.
fn race_store() -> (Arc<LooseRaceVfs>, Arc<BlockStore>) {
    let vfs = LooseRaceVfs::new();
    let store = Arc::new(BlockStore::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap());
    store.set_cache_capacity_bytes(0).unwrap();
    (vfs, store)
}

/// A verified, unpublished segment holding exactly `payload`.
fn segment_holding(
    store: &BlockStore,
    segment_number: usize,
    payload: &[u8],
) -> PayloadSegmentReference {
    let id = BlockId::for_payload(payload);
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(catalog_segment_id(segment_number), vec![id], |_| {
            Ok(payload.to_vec())
        })
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store.verify_payload_segment(&reference).unwrap();
    reference
}

#[test]
fn a_hint_read_never_overwrites_a_newer_location_learned_during_verification() {
    let (vfs, store) = race_store();
    let payload = b"same bytes, two verified locations";
    let id = BlockId::for_payload(payload);
    let first = segment_holding(&store, 1, payload);
    let second = segment_holding(&store, 2, payload);
    let manifest = PayloadManifest::new(vec![first, second]).unwrap();
    store
        .read_hints
        .write()
        .unwrap()
        .remember(id, first.segment_id);
    store.save_read_hints().unwrap();
    let reopened = Arc::new(BlockStore::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap());
    reopened
        .install_recovery_payload_manifest(manifest.clone())
        .unwrap();
    let updating = Arc::clone(&reopened);
    let path =
        Path::new("/data/payload-segments").join(format!("{}.pseg", first.segment_id.simple()));
    vfs.arm_before_metadata(path, move || {
        updating
            .read_hints
            .write()
            .unwrap()
            .remember(id, second.segment_id);
    });
    assert_eq!(reopened.get_from_read_hint(id).unwrap(), payload);
    assert_eq!(
        reopened.read_hints.read().unwrap().candidate(id, &manifest),
        Some(second)
    );
}

/// Read order for a block that is both loose and packed while the catalog
/// holding it stays installed (docs/TOFUDB_ONLINE_GC.md, "Redundant loose
/// copies of catalogued blocks"). Under a covering filter every read path
/// resolves the segment and never opens the loose file. Before the filter
/// is built (a clean open) `get` tries the loose file first, and a copy
/// unlinked between that stat and its open falls through to the same
/// segment. No path reports the block missing.
#[test]
fn a_catalogued_block_reads_through_its_segment_whatever_happens_to_its_loose_copy() {
    let (vfs, store) = race_store();
    let (mut catalog, _) = full_range_catalog(&store, 4, 16);
    let payload = b"both loose and packed".to_vec();
    let id = store.put_loose(&payload).unwrap();
    let path = store.path(id);
    catalog.push(segment_holding(&store, 9, &payload));
    let manifest = PayloadManifest::new(catalog).unwrap();
    store.install_payload_manifest(manifest.clone()).unwrap();
    let loose_opened = Arc::new(AtomicBool::new(false));
    let arm_unlink = |opened: &Arc<AtomicBool>| {
        let inner = vfs.inner.clone();
        let opened = Arc::clone(opened);
        let unlinked = path.clone();
        vfs.arm_before_open(path.clone(), move || {
            opened.store(true, Ordering::SeqCst);
            inner.remove_file(&unlinked).unwrap();
        });
    };
    arm_unlink(&loose_opened);
    assert_eq!(store.get(id).unwrap(), payload);
    assert_eq!(store.get_traversal(id).unwrap(), payload);
    assert_eq!(*store.get_shared(id).unwrap(), payload);
    assert_eq!(*store.get_materialized_shared(id).unwrap(), payload);
    assert_eq!(
        store.traversal_reader(|| Ok(())).unwrap().get(id).unwrap(),
        payload
    );
    assert!(
        !loose_opened.load(Ordering::SeqCst),
        "a covering filter never sends a catalogued block to its loose copy"
    );

    let reopened = BlockStore::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    reopened.set_cache_capacity_bytes(0).unwrap();
    reopened
        .install_recovery_payload_manifest(manifest)
        .unwrap();
    assert!(
        !reopened.packed_filter.read().unwrap().built,
        "fixture: a clean open builds no filter"
    );
    assert_eq!(reopened.get(id).unwrap(), payload);
    assert!(
        loose_opened.load(Ordering::SeqCst),
        "an unbuilt filter tries the loose copy first"
    );
    assert_eq!(
        vfs.inner.metadata(&path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(reopened.get(id).unwrap(), payload);
    assert_eq!(reopened.get_traversal(id).unwrap(), payload);
    assert_eq!(
        reopened
            .traversal_reader(|| Ok(()))
            .unwrap()
            .get(id)
            .unwrap(),
        payload
    );
}

/// A reader whose catalog view predates the publication that packed a
/// block can find the block's loose copy at its stat and lose it before
/// its open: loose compaction removes each copy right after it publishes,
/// and the online collector removes every loose copy of a catalogued
/// block. Such a miss consults the installed catalog like a missing file
/// does. Before the fix the open's NotFound reached the reader.
#[test]
fn a_loose_copy_unlinked_between_a_readers_stat_and_open_resolves_through_the_new_catalog() {
    let (vfs, store) = race_store();
    let (mut catalog, _) = full_range_catalog(&store, 4, 16);
    store
        .install_payload_manifest(PayloadManifest::new(catalog.clone()).unwrap())
        .unwrap();
    let payload = b"loose until a publication packs it".to_vec();
    let id = store.put_loose(&payload).unwrap();
    assert!(
        store.packed_filter_excludes(id).unwrap().is_some(),
        "fixture: a covering filter excludes it"
    );
    let path = store.path(id);
    {
        let store = Arc::clone(&store);
        let inner = vfs.inner.clone();
        let payload = payload.clone();
        let unlinked = path.clone();
        vfs.arm_before_open(path.clone(), move || {
            catalog.push(segment_holding(&store, 9, &payload));
            store
                .install_payload_manifest(PayloadManifest::new(catalog).unwrap())
                .unwrap();
            inner.remove_file(&unlinked).unwrap();
        });
    }
    assert_eq!(store.get(id).unwrap(), payload);
    assert_eq!(
        vfs.inner.metadata(&path).unwrap_err().kind(),
        io::ErrorKind::NotFound,
        "the copy went after the stat"
    );
}

/// The same race when the filter cannot exclude the block (stale bits of
/// retired segments, or a false positive) and no catalogued segment was a
/// candidate, so the packed path probed nothing: a publication that packs
/// the block and unlinks its copy before the reader's stat must still be
/// consulted. Before the fix an empty candidate list made the miss final.
#[test]
fn a_loose_miss_with_no_catalog_candidate_rechecks_a_later_publication() {
    let (vfs, store) = race_store();
    let (mut catalog, _) = full_range_catalog(&store, 4, 16);
    store
        .install_payload_manifest(PayloadManifest::new(catalog.clone()).unwrap())
        .unwrap();
    let payload = b"loose behind a filter false positive".to_vec();
    let id = store.put_loose(&payload).unwrap();
    store.note_packed(&[id]).unwrap();
    assert_eq!(
        store.packed_filter_excludes(id).unwrap(),
        None,
        "fixture: the filter cannot exclude it"
    );
    assert!(
        store.payload_segment_candidates(id).unwrap().is_empty(),
        "fixture: no segment is a candidate"
    );
    let path = store.path(id);
    {
        let store = Arc::clone(&store);
        let inner = vfs.inner.clone();
        let payload = payload.clone();
        let unlinked = path.clone();
        vfs.arm_before_metadata(path.clone(), move || {
            catalog.push(segment_holding(&store, 9, &payload));
            store
                .install_payload_manifest(PayloadManifest::new(catalog).unwrap())
                .unwrap();
            inner.remove_file(&unlinked).unwrap();
        });
    }
    assert_eq!(store.get(id).unwrap(), payload);
}

/// Writers off the authority mutex (a rotation's encode, a pack adoption's
/// publication, history promotion's loose fallback) stat a loose file and
/// then open it, while an online-GC hold may unlink a redundant copy
/// between the two. `put_loose` then publishes the file like a missing
/// one. Before the fix the open's NotFound failed the writer.
#[test]
fn put_loose_publishes_again_a_copy_unlinked_after_its_stat() {
    let (vfs, store) = race_store();
    let payload = b"republished by an off-mutex writer".to_vec();
    let id = store.put_loose(&payload).unwrap();
    vfs.unlink_before_open(store.path(id));
    assert_eq!(store.put_loose(&payload).unwrap(), id);
    drop(store);
    vfs.inner.crash().unwrap();
    let reopened =
        BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.inner.clone())).unwrap();
    assert_eq!(reopened.get(id).unwrap(), payload);
}

/// A staged block's materialization takes the missing-file path when its
/// loose copy goes between the stat and the open.
#[test]
fn flushing_a_staged_block_materializes_a_copy_unlinked_after_its_stat() {
    let (vfs, store) = race_store();
    let payload = b"staged over an existing loose copy".to_vec();
    let id = store.put_loose(&payload).unwrap();
    assert_eq!(store.put_deferred_fresh(&payload).unwrap(), (id, true));
    vfs.unlink_before_open(store.path(id));
    store.flush_pending_subset(&BTreeSet::from([id])).unwrap();
    assert!(store.pending_payload(id).unwrap().is_none());
    drop(store);
    vfs.inner.crash().unwrap();
    let reopened =
        BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.inner.clone())).unwrap();
    assert_eq!(reopened.get(id).unwrap(), payload);
}

/// An fsync-only mark skips a copy that goes between the stat and the
/// open, exactly as it skips one the stat already finds missing.
#[test]
fn flushing_a_sync_mark_skips_a_copy_unlinked_after_its_stat() {
    let (vfs, store) = race_store();
    let id = store
        .put_loose(b"synced while an online-GC hold unlinks it")
        .unwrap();
    store.stage_pending_sync(id).unwrap();
    assert!(store.pending.lock().unwrap().sync_only.contains(&id));
    vfs.unlink_before_open(store.path(id));
    store.flush_pending_subset(&BTreeSet::new()).unwrap();
    assert!(!store.pending.lock().unwrap().sync_only.contains(&id));
}
/// An install that cannot read a segment the filter does not cover leaves
/// its publication uncovered: lookups keep the exact catalog path and stay
/// correct, and the next publication reads the segment and covers again.
#[test]
fn unreadable_uncovered_segment_leaves_its_publication_on_exact_probes() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (mut catalog, _) = full_range_catalog(&store, 4, 16);
    store
        .install_payload_manifest(PayloadManifest::new(catalog.clone()).unwrap())
        .unwrap();
    // A segment this store never verified, like one whose coverage record
    // a saturation rebuild dropped.
    let payload = b"published while its index was unreadable".to_vec();
    let id = BlockId::for_payload(&payload);
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(catalog_segment_id(9), vec![id], |_| Ok(payload.clone()))
        .unwrap();
    catalog.push(
        PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )
        .unwrap(),
    );
    let covered = |store: &BlockStore| {
        store.filter_covers_installed_catalog(&store.packed_filter.read().unwrap())
    };
    vfs.arm_fault(Some(FaultRule {
        operation_number: 1,
        action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
    }))
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(catalog.clone()).unwrap())
        .unwrap();
    assert_eq!(
        vfs.trace().unwrap().first(),
        Some(&Operation::Metadata),
        "the fault must hit the cover read"
    );
    assert!(!covered(&store));
    let missing = BlockId::for_payload(b"never written");
    assert!(
        store.packed_filter_may_contain(missing).unwrap(),
        "an uncovered publication excludes nothing"
    );
    assert_eq!(
        store.get(missing).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(store.get(id).unwrap(), payload);
    store
        .install_payload_manifest(PayloadManifest::new(catalog).unwrap())
        .unwrap();
    assert!(covered(&store));
    assert!(!store.packed_filter_may_contain(missing).unwrap());
    assert!(store.packed_filter_may_contain(id).unwrap());
}

/// Live shape on 2026-10-31: about 4,091 full-range catalogued segments and
/// a payload catalog publication every few seconds (checkpoint packs,
/// adoption merges, GC rewrites and drops, history promotion batches).
/// Negative packed-filter answers covered only the first publication, so
/// after any later one every cold read of a loose block, every lookup of a
/// missing block and every dedupe probe of new content checked one witness
/// per catalogued segment and verified the whole index of each witness
/// false positive into the verified-index cache. Every publication now
/// keeps the filter covering the catalog it installs: those lookups touch
/// no segment, while every catalogued block still passes the filter.
#[test]
fn cold_loose_reads_skip_the_catalog_after_successive_publications() {
    const SEGMENTS: usize = 256;
    const BLOCKS: usize = 64;
    const LOOKUPS: usize = 32;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (mut catalog, packed_probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    // Full indexes of about ten segments fit; witnesses cover the catalog.
    store.set_segment_index_cache_bytes(32 * 1024).unwrap();
    let segment_store = store.payload_segment_store().unwrap();
    let create = |seed: usize, payloads: &BTreeMap<BlockId, Vec<u8>>| {
        let segment = segment_store
            .create(
                catalog_segment_id(seed),
                payloads.keys().copied().collect(),
                |id| Ok(payloads[&id].clone()),
            )
            .unwrap();
        PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )
        .unwrap()
    };
    let fresh = |label: &str, count: usize| -> BTreeMap<BlockId, Vec<u8>> {
        (0..count)
            .map(|number| {
                let bytes = format!("{label}-{number}").into_bytes();
                (BlockId::for_payload(&bytes), bytes)
            })
            .collect()
    };
    let contents = |reference: &PayloadSegmentReference| -> BTreeMap<BlockId, Vec<u8>> {
        let segment = segment_store.open_segment(reference.segment_id).unwrap();
        segment
            .block_ids()
            .map(|id| (id, segment.get(id).unwrap().unwrap()))
            .collect()
    };
    let publish = |catalog: &[PayloadSegmentReference]| {
        store
            .install_payload_manifest(PayloadManifest::new(catalog.to_vec()).unwrap())
            .unwrap();
        store.filter_covers_installed_catalog(&store.packed_filter.read().unwrap())
    };
    let mut coverage = vec![("initial", publish(&catalog))];
    // Checkpoint pack: a fresh segment verified and noted before publication.
    let checkpoint = fresh("checkpoint-pack", BLOCKS);
    catalog.push(create(SEGMENTS, &checkpoint));
    store
        .verify_payload_segment(catalog.last().unwrap())
        .unwrap();
    store
        .note_packed(&checkpoint.keys().copied().collect::<Vec<_>>())
        .unwrap();
    coverage.push(("checkpoint pack", publish(&catalog)));
    // Full-catalog adoption: the packer verified and noted its pack; the
    // merged copy that replaces the smallest segment is only verified.
    let incoming = fresh("adopted-pack", 8);
    store
        .verify_payload_segment(&create(SEGMENTS + 1, &incoming))
        .unwrap();
    store
        .note_packed(&incoming.keys().copied().collect::<Vec<_>>())
        .unwrap();
    let mut merged = contents(&catalog[0]);
    merged.extend(incoming);
    catalog[0] = create(SEGMENTS + 2, &merged);
    store.verify_payload_segment(&catalog[0]).unwrap();
    coverage.push(("adoption merge", publish(&catalog)));
    // GC rewrite: a verified subset replaces a segment.
    let mut survivors = contents(&catalog[1]);
    let dead: Vec<BlockId> = survivors.keys().copied().step_by(2).collect();
    for id in &dead {
        survivors.remove(id);
    }
    catalog[1] = create(SEGMENTS + 3, &survivors);
    store.verify_payload_segment(&catalog[1]).unwrap();
    coverage.push(("gc rewrite", publish(&catalog)));
    // GC consolidation that drops a segment without a replacement.
    catalog.remove(2);
    coverage.push(("gc drop", publish(&catalog)));
    // History promotion: a verified and noted batch published together.
    for (seed, label) in [(SEGMENTS + 4, "history-a"), (SEGMENTS + 5, "history-b")] {
        let batch = fresh(label, BLOCKS);
        catalog.push(create(seed, &batch));
        store
            .verify_payload_segment(catalog.last().unwrap())
            .unwrap();
        store
            .note_packed(&batch.keys().copied().collect::<Vec<_>>())
            .unwrap();
    }
    coverage.push(("history promotion", publish(&catalog)));

    let loose: Vec<(BlockId, Vec<u8>)> = (0..LOOKUPS)
        .map(|number| {
            let payload = format!("loose-after-publications-{number}").into_bytes();
            (store.put(&payload).unwrap(), payload)
        })
        .collect();
    // One block of each of the last original segments, which no
    // publication touched and no read hint names.
    let packed: Vec<(BlockId, Vec<u8>)> = (SEGMENTS - LOOKUPS..SEGMENTS)
        .map(|segment_number| {
            let id = packed_probes[segment_number];
            (id, catalog_layout(segment_number, BLOCKS, id).2)
        })
        .collect();
    store.cache.write().unwrap().clear();
    // [witness checks, whole indexes read, their bytes, verified-index
    // cache admissions, VFS opens, VFS reads]
    let work = |run: &mut dyn FnMut()| -> [u64; 6] {
        crate::payload_segment::read_path_counters::take();
        crate::payload_segment::read_path_counters::take_index_work();
        vfs.arm_fault(None).unwrap();
        run();
        let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
        let (index_reads, index_bytes, admissions) =
            crate::payload_segment::read_path_counters::take_index_work();
        let trace = vfs.trace().unwrap();
        let count =
            |kind: Operation| trace.iter().filter(|operation| **operation == kind).count() as u64;
        [
            witness_checks,
            index_reads,
            index_bytes,
            admissions,
            count(Operation::Open),
            count(Operation::Read),
        ]
    };
    let loose_work = work(&mut || {
        for (id, payload) in &loose {
            assert_eq!(&store.get(*id).unwrap(), payload);
        }
    });
    let missing_work = work(&mut || {
        for number in 0..LOOKUPS {
            let id = BlockId::for_payload(format!("never-written-{number}").as_bytes());
            assert_eq!(store.get(id).unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    });
    let dedupe_work = work(&mut || {
        for number in 0..LOOKUPS {
            assert!(
                store
                    .put_deferred(format!("fresh-dedupe-{number}").as_bytes())
                    .unwrap()
                    .1
            );
        }
    });
    let packed_work = work(&mut || {
        for (id, payload) in &packed {
            assert_eq!(&store.get(*id).unwrap(), payload);
        }
    });
    let per_lookup = |work: [u64; 6]| {
        let lookups = LOOKUPS as f64;
        format!(
            "witness_checks={:.1} index_reads={:.2} index_bytes={:.0} index_admissions={:.2} opens={:.2} reads={:.2}",
            work[0] as f64 / lookups, work[1] as f64 / lookups, work[2] as f64 / lookups,
            work[3] as f64 / lookups, work[4] as f64 / lookups, work[5] as f64 / lookups,
        )
    };
    eprintln!(
        "cold_reads_after_publications segments={} coverage={coverage:?}\n  loose: {}\n  missing: {}\n  dedupe: {}\n  packed: {}",
        catalog.len(), per_lookup(loose_work), per_lookup(missing_work), per_lookup(dedupe_work),
        per_lookup(packed_work),
    );
    for reference in &catalog {
        for id in segment_store
            .open_segment(reference.segment_id)
            .unwrap()
            .block_ids()
        {
            assert!(
                store.packed_filter_may_contain(id).unwrap(),
                "a catalogued block failed the packed filter"
            );
        }
    }
    assert!(
        coverage.iter().all(|(_, covered)| *covered),
        "a publication left the filter stale: {coverage:?}"
    );
    for (label, work) in [
        ("loose", loose_work),
        ("missing", missing_work),
        ("dedupe", dedupe_work),
    ] {
        assert_eq!(work[0], 0, "{label} lookups checked segment witnesses");
        assert_eq!(
            (work[1], work[3]),
            (0, 0),
            "{label} lookups read or admitted segment indexes"
        );
    }
    // A loose read opens and reads only its own file; misses and dedupe
    // probes of new content open nothing.
    assert_eq!(
        (loose_work[4], loose_work[5]),
        (LOOKUPS as u64, LOOKUPS as u64)
    );
    assert_eq!((missing_work[4], missing_work[5]), (0, 0));
    assert_eq!((dedupe_work[4], dedupe_work[5]), (0, 0));
}

fn catalog_segment_id(segment_number: usize) -> Uuid {
    let mut segment_id = [0xc5_u8; 16];
    segment_id[..8].copy_from_slice(&(segment_number as u64).to_be_bytes());
    Uuid::from_bytes(segment_id)
}

/// (index position, payload offset, payload) of `id` in segment
/// `segment_number` of a `full_range_catalog` of `blocks`-block segments.
fn catalog_layout(segment_number: usize, blocks: usize, id: BlockId) -> (u64, u64, Vec<u8>) {
    let mut payloads: Vec<_> = (0..blocks)
        .map(|block_number| {
            let bytes = format!("catalog-{segment_number}-{block_number}").into_bytes();
            (BlockId::for_payload(&bytes), bytes)
        })
        .collect();
    payloads.sort_by_key(|(candidate, _)| *candidate);
    let mut offset = 48_u64;
    for (position, (candidate, bytes)) in payloads.into_iter().enumerate() {
        if candidate == id {
            return (position as u64, offset, bytes);
        }
        offset += bytes.len() as u64;
    }
    panic!("block is not in catalog segment {segment_number}");
}

fn flip_segment_byte(vfs: &DeterministicVfs, segment_id: Uuid, offset: u64) {
    let path = Path::new("/data/payload-segments").join(format!("{}.pseg", segment_id.simple()));
    let mut file = vfs
        .open(
            &path,
            OpenRequest {
                read: true,
                write: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    let mut byte = [0_u8; 1];
    file.read_exact_at(offset, &mut byte).unwrap();
    file.write_all_at(offset, &[byte[0] ^ 0x5a]).unwrap();
    sync_all_barrier(file.as_mut()).unwrap();
}

/// Live shape on 2026-10-31 (docs/TOFUDB_BLOCK_READ_PATH.md, "Catalog
/// location table for whole-store passes"): each lookup of the exact
/// catalog path checks one witness per catalogued segment and verifies the
/// owning segment's whole index on every verified-index cache miss. A
/// traversal reader reads each index once, then resolves a block with one
/// table candidate, one index-entry read and one payload read, and admits
/// nothing to the verified-index or payload caches.
#[test]
fn traversal_reader_resolves_catalogued_blocks_with_one_candidate_and_two_reads() {
    const SEGMENTS: usize = 48;
    const BLOCKS: usize = 512;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store.set_segment_index_cache_bytes(128 * 1024).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    let reads = |vfs: &DeterministicVfs| {
        vfs.trace()
            .unwrap()
            .iter()
            .filter(|operation| **operation == Operation::Read)
            .count()
    };
    let before = reads(&vfs);
    let reader = store.traversal_reader(|| Ok(())).unwrap();
    assert_eq!(
        reads(&vfs) - before,
        3 * SEGMENTS,
        "header, trailer and index of each segment, once"
    );
    let (located, unindexed, resident_bytes) = reader.location_table_shape();
    assert_eq!((located, unindexed), (SEGMENTS * BLOCKS, 0));
    assert!(resident_bytes >= 8 * SEGMENTS * BLOCKS);
    crate::payload_segment::read_path_counters::take();
    let before = reads(&vfs);
    for id in &probes {
        assert!(reader.get(*id).unwrap().starts_with(b"catalog-"));
    }
    let located_reads = reads(&vfs) - before;
    assert_eq!(
        located_reads,
        2 * probes.len(),
        "one index entry and one payload read per block"
    );
    assert_eq!(
        crate::payload_segment::read_path_counters::take(),
        (0, probes.len() as u64)
    );
    assert!(store
        .payload_segment_store()
        .unwrap()
        .resident_index_ids_for_test()
        .is_empty());
    assert!(probes.iter().all(|id| !store.cache_contains_for_test(*id)));
    drop(reader);
    set_catalog_locations_disabled_for_test(true);
    let before = reads(&vfs);
    for id in &probes {
        assert!(store.get_traversal(*id).unwrap().starts_with(b"catalog-"));
    }
    let exact_reads = reads(&vfs) - before;
    set_catalog_locations_disabled_for_test(false);
    let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
    assert!(witness_checks >= (SEGMENTS * probes.len()) as u64);
    assert!(
        exact_reads >= 4 * probes.len(),
        "a whole verified index per cold block"
    );
    println!(
        "traversal_reader located_reads={located_reads} exact_reads={exact_reads} \
        exact_witness_checks={witness_checks} table_bytes={resident_bytes} blocks={}",
        probes.len()
    );
}

/// Damage after a reader learned a position never yields other bytes and
/// never hides a block: a corrupt payload or index entry ends in the exact
/// path's typed integrity error, a misplaced table entry still resolves
/// through the exact path, and a segment whose index fails verification
/// while the table is built is left to the exact path, which reports it.
#[test]
fn traversal_reader_damage_never_yields_other_bytes_or_drops_a_block() {
    const SEGMENTS: usize = 8;
    const BLOCKS: usize = 64;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    let index_offset = |segment_number: usize| {
        let reference = references
            .iter()
            .find(|reference| reference.segment_id == catalog_segment_id(segment_number))
            .unwrap();
        48 + reference.payload_bytes
    };
    // Byte 33 of an entry is inside its payload offset: the ID still matches.
    let (position, _, _) = catalog_layout(0, BLOCKS, probes[0]);
    flip_segment_byte(
        &vfs,
        catalog_segment_id(0),
        index_offset(0) + position * 48 + 33,
    );
    let mut reader = store.traversal_reader(|| Ok(())).unwrap();
    // The reader's fallbacks below must be the exact path, not the table
    // this reader just published.
    set_catalog_locations_disabled_for_test(true);
    assert_eq!(
        reader.location_table_shape().1,
        1,
        "the unverifiable index stays out of the table"
    );
    assert_eq!(
        reader.get(probes[0]).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let (_, payload_offset, _) = catalog_layout(1, BLOCKS, probes[1]);
    flip_segment_byte(&vfs, catalog_segment_id(1), payload_offset);
    assert_eq!(
        reader.get(probes[1]).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let (position, _, _) = catalog_layout(2, BLOCKS, probes[2]);
    flip_segment_byte(
        &vfs,
        catalog_segment_id(2),
        index_offset(2) + position * 48 + 33,
    );
    assert_eq!(
        reader.get(probes[2]).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let (_, _, expected) = catalog_layout(3, BLOCKS, probes[3]);
    assert_eq!(
        reader
            .location_table_mut_for_test()
            .unwrap()
            .misplace_for_test(probes[3]),
        1
    );
    crate::payload_segment::read_path_counters::take();
    assert_eq!(reader.get(probes[3]).unwrap(), expected);
    let (witness_checks, candidates) = crate::payload_segment::read_path_counters::take();
    assert_eq!(candidates, 1);
    assert!(
        witness_checks > 0,
        "the exact path resolved the misplaced block"
    );

    for (segment_number, id) in probes.iter().enumerate().skip(4) {
        assert_eq!(
            reader.get(*id).unwrap(),
            catalog_layout(segment_number, BLOCKS, *id).2
        );
    }
    set_catalog_locations_disabled_for_test(false);
}

/// Blocks written or re-homed after the reader's table was built resolve
/// through the loose file or the exact catalog path; only that path
/// reports a block missing.
#[test]
fn traversal_reader_follows_blocks_published_or_moved_after_its_table() {
    const BLOCKS: usize = 32;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, probes) = full_range_catalog(&store, 2, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    let reader = store.traversal_reader(|| Ok(())).unwrap();
    let segment_store = store.payload_segment_store().unwrap();

    let loose = store.put_loose(b"written-after-the-table").unwrap();
    assert_eq!(reader.get(loose).unwrap(), b"written-after-the-table");

    let packed_payload = b"packed-after-the-table".to_vec();
    let packed = BlockId::for_payload(&packed_payload);
    let added = segment_store
        .create(catalog_segment_id(7), vec![packed], |_| {
            Ok(packed_payload.clone())
        })
        .unwrap();
    let added = PayloadSegmentReference::new(
        added.metadata(),
        added.first_block_id(),
        added.last_block_id(),
    )
    .unwrap();
    let moved_payloads: BTreeMap<BlockId, Vec<u8>> = (0..BLOCKS)
        .map(|block_number| {
            let bytes = format!("catalog-0-{block_number}").into_bytes();
            (BlockId::for_payload(&bytes), bytes)
        })
        .collect();
    let moved = segment_store
        .create(
            catalog_segment_id(8),
            moved_payloads.keys().copied().collect(),
            |id| Ok(moved_payloads[&id].clone()),
        )
        .unwrap();
    let moved = PayloadSegmentReference::new(
        moved.metadata(),
        moved.first_block_id(),
        moved.last_block_id(),
    )
    .unwrap();
    let retained = *references
        .iter()
        .find(|reference| reference.segment_id == catalog_segment_id(1))
        .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![retained, added, moved]).unwrap())
        .unwrap();
    segment_store.remove_segment(catalog_segment_id(0)).unwrap();

    assert_eq!(reader.get(packed).unwrap(), packed_payload);
    assert_eq!(reader.get(probes[0]).unwrap(), moved_payloads[&probes[0]]);
    assert!(reader.get(probes[1]).unwrap().starts_with(b"catalog-1-"));
    let missing = BlockId::for_payload(b"never written");
    assert_eq!(
        reader.get(missing).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

fn segment_reads(vfs: &DeterministicVfs) -> usize {
    vfs.trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count()
}

/// Live shape on 2026-11-06 (docs/TOFUDB_BLOCK_READ_PATH.md, "Published
/// catalog location table"): a foreground cold read of a packed block
/// copied and sorted one candidate per catalogued segment, checked every
/// segment witness and verified the whole index of its owner and of each
/// witness false positive missing from the verified-index cache. With the
/// published table it costs one candidate, one index-entry read and one
/// payload read; no witness is checked and no index is read or admitted.
#[test]
fn foreground_cold_packed_reads_resolve_through_the_published_location_table() {
    const SEGMENTS: usize = 48;
    const BLOCKS: usize = 512;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store.set_segment_index_cache_bytes(128 * 1024).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let (published, table) = store.published_catalog_locations_for_test().unwrap();
    assert_eq!(published, store.installed_catalog_publication_for_test());
    assert_eq!(table.located_blocks(), SEGMENTS * BLOCKS);

    crate::payload_segment::read_path_counters::take();
    crate::payload_segment::read_path_counters::take_index_work();
    let before = segment_reads(&vfs);
    for id in &probes {
        assert!(store.get(*id).unwrap().starts_with(b"catalog-"));
    }
    let located_reads = segment_reads(&vfs) - before;
    assert_eq!(
        located_reads,
        2 * probes.len(),
        "one index entry and one payload read per block"
    );
    assert_eq!(
        crate::payload_segment::read_path_counters::take(),
        (0, probes.len() as u64)
    );
    assert_eq!(
        crate::payload_segment::read_path_counters::take_index_work(),
        (0, 0, 0)
    );
    assert!(store
        .payload_segment_store()
        .unwrap()
        .resident_index_ids_for_test()
        .is_empty());

    set_catalog_locations_disabled_for_test(true);
    let before = segment_reads(&vfs);
    for id in &probes {
        assert!(store.get(*id).unwrap().starts_with(b"catalog-"));
    }
    let exact_reads = segment_reads(&vfs) - before;
    set_catalog_locations_disabled_for_test(false);
    let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
    let (index_reads, index_bytes, _) =
        crate::payload_segment::read_path_counters::take_index_work();
    assert!(witness_checks >= (SEGMENTS * probes.len()) as u64);
    assert!(
        index_reads >= probes.len() as u64,
        "a whole verified index per cold block"
    );
    println!(
        "foreground located_reads={located_reads} exact_reads={exact_reads} \
        exact_witness_checks={witness_checks} exact_index_reads={index_reads} \
        exact_index_bytes={index_bytes} blocks={}",
        probes.len()
    );
}

/// A current table proves a block absent from the installed catalog: the
/// read goes straight to the loose copy and a missing block is reported
/// without a witness walk or an index read, also before the packed filter
/// is built (a clean open).
#[test]
fn a_current_location_table_sends_uncatalogued_blocks_to_their_loose_copy() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, _) = full_range_catalog(&store, 8, 64);
    let manifest = PayloadManifest::new(references).unwrap();
    let loose = store.put_loose(b"loose beside the catalog").unwrap();
    drop(store);
    let reopened = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone())).unwrap();
    reopened.set_cache_capacity_bytes(0).unwrap();
    reopened
        .install_recovery_payload_manifest(manifest)
        .unwrap();
    assert!(
        !reopened.packed_filter.read().unwrap().built,
        "fixture: a clean open builds no filter"
    );
    let missing = BlockId::for_payload(b"never written");
    crate::payload_segment::read_path_counters::take();
    assert_eq!(
        reopened.get(missing).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(
        crate::payload_segment::read_path_counters::take().0 >= 8,
        "without a table a miss walks every witness"
    );

    drop(reopened.traversal_reader(|| Ok(())).unwrap());
    crate::payload_segment::read_path_counters::take_index_work();
    assert_eq!(reopened.get(loose).unwrap(), b"loose beside the catalog");
    assert_eq!(
        reopened.get(missing).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(crate::payload_segment::read_path_counters::take(), (0, 0));
    assert_eq!(
        crate::payload_segment::read_path_counters::take_index_work().0,
        0
    );
}

/// docs/TOFUDB_BLOCK_READ_PATH.md, "Published catalog location table": a
/// derivation writes into the table the published one replaced, once no
/// reader holds it, so the published table and its spare alternate
/// between two allocations instead of mapping a fresh one per
/// publication. Before the change every derivation allocated exactly its
/// entries; here the catalog that shrinks at the third derivation keeps
/// the larger allocation of the first. A table a reader still holds, as a
/// whole-store pass holds its table for its whole mark, is never written:
/// that derivation allocates.
#[test]
fn derivations_write_into_the_retired_table_once_no_reader_holds_it() {
    const BLOCKS: usize = 32;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store.set_cache_capacity_bytes(0).unwrap();
    let (references, _) = full_range_catalog(&store, 6, BLOCKS);
    let derive = |segments: usize| {
        store
            .install_payload_manifest(
                PayloadManifest::new(references[..segments].to_vec()).unwrap(),
            )
            .unwrap();
        assert!(store.advance_catalog_locations().unwrap());
        let (_, table) = store.published_catalog_locations_for_test().unwrap();
        let fresh = store
            .payload_segment_store()
            .unwrap()
            .build_location_table(&references[..segments], || Ok(()))
            .unwrap();
        assert_eq!(
            table.located_entries_for_test(),
            fresh.located_entries_for_test()
        );
        table
    };
    store
        .install_payload_manifest(PayloadManifest::new(references[..4].to_vec()).unwrap())
        .unwrap();
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let (_, initial) = store.published_catalog_locations_for_test().unwrap();
    let initial_base_allocation = initial.entries_allocation_for_test();
    drop(initial);
    let first = derive(5);
    assert_eq!(
        first.entries_allocation_for_test(),
        initial_base_allocation,
        "pure append derivation shares the untouched base run zero-copy"
    );
    assert_eq!(first.run_count_for_test(), 2);
    drop(first);
    drop(derive(6));
    let third = derive(3);
    let (third_allocation, third_capacity) = (
        third.entries_allocation_for_test(),
        third.entries_capacity_for_test(),
    );
    let held_entries = third.located_entries_for_test();
    // Derive with a drop while `third` is still held: must never overwrite `third`.
    let fourth = derive(2);
    assert_ne!(fourth.entries_allocation_for_test(), third_allocation);
    assert_eq!(
        third.located_entries_for_test(),
        held_entries,
        "a table a reader holds is never written"
    );
    // Drop `third`, derive again, then a drop reuses the retired unshared allocation.
    drop(third);
    drop(fourth);
    let fifth = derive(4);
    drop(fifth);
    let sixth = derive(2);
    assert!(sixth.entries_capacity_for_test() >= 2 * BLOCKS && third_capacity >= 3 * BLOCKS);
}

/// Each publication's table is derived from the previous one: kept
/// segments' entries are renumbered, a dropped segment's entries leave and
/// only segments the old table did not index are read. The result locates
/// exactly what a fresh build of the installed catalog locates. Until it
/// is derived the stale table answers nothing, so no read can resolve
/// through a segment the installed catalog no longer names.
#[test]
fn derived_catalog_locations_equal_a_fresh_build_of_each_publication() {
    const BLOCKS: usize = 64;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store.set_cache_capacity_bytes(0).unwrap();
    let (references, probes) = full_range_catalog(&store, 4, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    assert!(
        !store.advance_catalog_locations().unwrap(),
        "nothing to derive from before a pass publishes"
    );
    drop(store.traversal_reader(|| Ok(())).unwrap());
    assert!(
        !store.advance_catalog_locations().unwrap(),
        "a current table needs no derivation"
    );

    // An adoption-style merge re-homes segment 0 into segment 8, and
    // segment 7 adds new content.
    let segment_store = store.payload_segment_store().unwrap();
    let added_payload = b"packed-after-the-table".to_vec();
    let added = segment_holding(&store, 7, &added_payload);
    let moved_payloads: BTreeMap<BlockId, Vec<u8>> = (0..BLOCKS)
        .map(|block_number| {
            let bytes = format!("catalog-0-{block_number}").into_bytes();
            (BlockId::for_payload(&bytes), bytes)
        })
        .collect();
    let moved = segment_store
        .create(
            catalog_segment_id(8),
            moved_payloads.keys().copied().collect(),
            |id| Ok(moved_payloads[&id].clone()),
        )
        .unwrap();
    let moved = PayloadSegmentReference::new(
        moved.metadata(),
        moved.first_block_id(),
        moved.last_block_id(),
    )
    .unwrap();
    let mut catalog = references[1..].to_vec();
    catalog.extend([added, moved]);
    store
        .install_payload_manifest(PayloadManifest::new(catalog.clone()).unwrap())
        .unwrap();
    segment_store.remove_segment(catalog_segment_id(0)).unwrap();

    crate::payload_segment::read_path_counters::take();
    assert_eq!(store.get(probes[0]).unwrap(), moved_payloads[&probes[0]]);
    let (witness_checks, candidates) = crate::payload_segment::read_path_counters::take();
    assert!(
        witness_checks > 0 && candidates == 0,
        "a segment the installed catalog dropped never answers"
    );

    crate::payload_segment::read_path_counters::take_index_work();
    assert!(store.advance_catalog_locations().unwrap());
    let (index_reads, _, _) = crate::payload_segment::read_path_counters::take_index_work();
    assert!(
        index_reads <= 2,
        "only the two added segments' indexes may be read, not {index_reads}"
    );
    let (derived_publication, derived) = store.published_catalog_locations_for_test().unwrap();
    assert_eq!(
        derived_publication,
        store.installed_catalog_publication_for_test()
    );
    let fresh = segment_store
        .build_location_table(&catalog, || Ok(()))
        .unwrap();
    assert_eq!(
        derived.located_entries_for_test(),
        fresh.located_entries_for_test()
    );
    assert_eq!(
        (derived.located_blocks(), derived.unindexed_segments()),
        (4 * BLOCKS + 1, 0)
    );

    crate::payload_segment::read_path_counters::take();
    assert_eq!(store.get(probes[0]).unwrap(), moved_payloads[&probes[0]]);
    assert_eq!(
        store.get(BlockId::for_payload(&added_payload)).unwrap(),
        added_payload
    );
    assert!(store.get(probes[1]).unwrap().starts_with(b"catalog-1-"));
    assert_eq!(crate::payload_segment::read_path_counters::take(), (0, 3));

    // Dropping the rest derives an empty table that still proves absence.
    store
        .install_payload_manifest(PayloadManifest::new(Vec::new()).unwrap())
        .unwrap();
    assert!(store.advance_catalog_locations().unwrap());
    let (_, empty) = store.published_catalog_locations_for_test().unwrap();
    assert_eq!((empty.located_blocks(), empty.unindexed_segments()), (0, 0));
}

/// A table a later catalog made stale still locates the blocks of the
/// segments that catalog kept, through reads and membership probes. The
/// segment it dropped never answers, so dedupe restages content whose only
/// copy it held, and only the derived table proves a block absent.
#[test]
fn stale_location_tables_locate_kept_segments_and_never_prove_absence() {
    const BLOCKS: usize = 32;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store.set_cache_capacity_bytes(0).unwrap();
    let (references, probes) = full_range_catalog(&store, 3, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let (built_for, _) = store.published_catalog_locations_for_test().unwrap();
    let added_payload = b"added-after-the-table".to_vec();
    let added_id = BlockId::for_payload(&added_payload);
    let added = segment_holding(&store, 7, &added_payload);
    store
        .install_payload_manifest(
            PayloadManifest::new(vec![references[1], references[2], added]).unwrap(),
        )
        .unwrap();
    assert_ne!(
        built_for,
        store.installed_catalog_publication_for_test(),
        "fixture: the table is stale"
    );

    assert_eq!(store.published_catalog_answer_for_test(probes[1]), "held");
    crate::payload_segment::read_path_counters::take();
    assert!(store.get(probes[1]).unwrap().starts_with(b"catalog-1-"));
    assert_eq!(
        store.catalogued_payload_segment(probes[2]).unwrap(),
        Some(catalog_segment_id(2))
    );
    assert_eq!(
        crate::payload_segment::read_path_counters::take(),
        (0, 2),
        "no catalog walk"
    );
    let missing = BlockId::for_payload(b"never written");
    for id in [probes[0], added_id, missing] {
        assert_eq!(store.published_catalog_answer_for_test(id), "unknown");
    }
    assert_eq!(store.get(added_id).unwrap(), added_payload);
    assert_eq!(
        store.get(probes[0]).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let (_, _, dropped_only_copy) = catalog_layout(0, BLOCKS, probes[0]);
    assert_eq!(
        store.put_deferred(&dropped_only_copy).unwrap(),
        (probes[0], true),
        "dedupe restages content whose only segment the installed catalog dropped"
    );

    assert!(store.advance_catalog_locations().unwrap());
    assert_eq!(store.published_catalog_answer_for_test(added_id), "held");
    for id in [probes[0], missing] {
        assert_eq!(store.published_catalog_answer_for_test(id), "absent");
    }
}

/// Writers probe dedupe under the authority mutex, and every online-GC
/// scan probes the membership of each live loose block. Both resolve a
/// catalogued block through the published table: one candidate each, no
/// witness walk, no whole-index read. The exact catalog path, the control
/// below, walks every witness per probe and verifies whole indexes.
#[test]
fn dedupe_and_membership_probes_resolve_through_the_published_table() {
    const SEGMENTS: usize = 16;
    const BLOCKS: usize = 64;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store.set_cache_capacity_bytes(0).unwrap();
    let (references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store.set_segment_index_cache_bytes(16 * 1024).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let probe_all = |store: &BlockStore| {
        for (segment_number, id) in probes.iter().enumerate() {
            assert_eq!(
                store.catalogued_payload_segment(*id).unwrap(),
                Some(catalog_segment_id(segment_number))
            );
            let (_, _, bytes) = catalog_layout(segment_number, BLOCKS, *id);
            assert_eq!(
                store.put_deferred(&bytes).unwrap(),
                (*id, false),
                "a packed copy dedupes"
            );
        }
    };
    crate::payload_segment::read_path_counters::take();
    crate::payload_segment::read_path_counters::take_index_work();
    probe_all(&store);
    assert_eq!(
        crate::payload_segment::read_path_counters::take(),
        (0, 2 * SEGMENTS as u64)
    );
    assert_eq!(
        crate::payload_segment::read_path_counters::take_index_work(),
        (0, 0, 0)
    );
    let fresh = b"content no segment holds".to_vec();
    assert_eq!(
        store.put_deferred(&fresh).unwrap(),
        (BlockId::for_payload(&fresh), true)
    );

    set_catalog_locations_disabled_for_test(true);
    probe_all(&store);
    set_catalog_locations_disabled_for_test(false);
    let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
    let (index_reads, index_bytes, _) =
        crate::payload_segment::read_path_counters::take_index_work();
    assert!(
        witness_checks >= 2 * (SEGMENTS * SEGMENTS) as u64,
        "{witness_checks}"
    );
    assert!(index_reads > 0);
    println!(
        "probes={} located_candidates={} exact_witness_checks={witness_checks} \
        exact_index_reads={index_reads} exact_index_bytes={index_bytes}",
        2 * SEGMENTS,
        2 * SEGMENTS
    );
}

/// The first table is built once, from every index of the installed
/// catalog; any published table, even a stale one, is derived from
/// instead of rebuilt.
#[test]
fn the_first_catalog_location_table_is_built_once() {
    const SEGMENTS: usize = 4;
    const BLOCKS: usize = 16;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    assert!(
        !store.publish_first_catalog_locations(|| Ok(())).unwrap(),
        "no catalog, no table"
    );
    let (references, _) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    assert!(store.publish_first_catalog_locations(|| Ok(())).unwrap());
    let (publication, table) = store.published_catalog_locations_for_test().unwrap();
    assert_eq!(publication, store.installed_catalog_publication_for_test());
    assert_eq!(table.located_blocks(), SEGMENTS * BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references[1..].to_vec()).unwrap())
        .unwrap();
    let before = segment_reads(&vfs);
    assert!(!store.publish_first_catalog_locations(|| Ok(())).unwrap());
    assert_eq!(
        segment_reads(&vfs) - before,
        0,
        "a stale table is never rebuilt"
    );
}

/// A whole-store pass reuses the published table while it describes the
/// installed catalog, derives a stale one, and builds, then publishes, a
/// table only when none was published.
#[test]
fn traversal_readers_share_the_current_published_location_table() {
    const SEGMENTS: usize = 6;
    const BLOCKS: usize = 32;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let (references, _) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    let before = segment_reads(&vfs);
    drop(store.traversal_reader(|| Ok(())).unwrap());
    assert_eq!(segment_reads(&vfs) - before, 3 * SEGMENTS);
    let before = segment_reads(&vfs);
    let reader = store.traversal_reader(|| Ok(())).unwrap();
    assert_eq!(
        segment_reads(&vfs) - before,
        0,
        "the current published table is reused"
    );
    assert_eq!(reader.location_table_shape().0, SEGMENTS * BLOCKS);
    drop(reader);

    store
        .install_payload_manifest(PayloadManifest::new(references[1..].to_vec()).unwrap())
        .unwrap();
    let before = segment_reads(&vfs);
    drop(store.traversal_reader(|| Ok(())).unwrap());
    assert_eq!(
        segment_reads(&vfs) - before,
        0,
        "a stale table is derived: a drop reads no index"
    );
    let (published, table) = store.published_catalog_locations_for_test().unwrap();
    assert_eq!(published, store.installed_catalog_publication_for_test());
    assert_eq!(table.located_blocks(), (SEGMENTS - 1) * BLOCKS);
}

/// Paired cold-read measurement for full-range catalogs on a real volume
/// (docs/TOFUDB_BLOCK_READ_PATH.md, "Catalog-wide negative witnesses").
/// `TOFU_DB_COLD_READ_BENCH_DIR` selects the volume; the defaults keep the
/// 2026-10-28 production ratios: membership filters of under a third of
/// the catalog fit the old quarter budget and full indexes of about 3%.
/// It reports per-read wall time plus this process's `rchar`/`syscr`
/// deltas for cold reads, warm reads, reads after only the payload cache
/// is cleared, and reads after a catalog replaces one segment with a
/// merged copy.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt-in cold packed-read benchmark; set TOFU_DB_COLD_READ_BENCH_DIR"]
fn cold_packed_read_measurement() {
    let Some(root) = std::env::var_os("TOFU_DB_COLD_READ_BENCH_DIR") else {
        return;
    };
    let env = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let segments = env("TOFU_DB_COLD_READ_BENCH_SEGMENTS", 512);
    let blocks = env("TOFU_DB_COLD_READ_BENCH_BLOCKS", 8_192);
    let reads = env("TOFU_DB_COLD_READ_BENCH_READS", 200);
    let filter_bytes = (blocks * 16).next_power_of_two() / 8;
    let budget = env(
        "TOFU_DB_COLD_READ_BENCH_BUDGET",
        4 * filter_bytes * segments * 29 / 100,
    );
    let directory =
        std::path::PathBuf::from(root).join(format!("cold-read-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&directory).unwrap();
    let (references, probes) = {
        let store = BlockStore::initialize(&directory).unwrap();
        full_range_catalog(&store, segments, blocks)
    };
    let io = || {
        let text = std::fs::read_to_string("/proc/self/io").unwrap();
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap()
        };
        (field("rchar:"), field("syscr:"))
    };
    let store = BlockStore::open(&directory).unwrap();
    store.set_cache_capacity_bytes(1 << 30).unwrap();
    store.set_segment_index_cache_bytes(budget).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    // Distinct segments in a fixed pseudo-random order: no cold read can
    // reuse a payload or index another cold read already brought in.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut chosen = probes.clone();
    for index in (1..chosen.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chosen.swap(index, (state % (index as u64 + 1)) as usize);
    }
    chosen.truncate(reads);
    let reads = chosen.len();
    let pass = |label: &str| {
        let (rchar, syscr) = io();
        let started = std::time::Instant::now();
        for id in &chosen {
            assert!(store.get(*id).unwrap().starts_with(b"catalog-"));
        }
        let elapsed = started.elapsed();
        let (rchar_after, syscr_after) = io();
        eprintln!(
            "cold_packed_read {label} segments={segments} blocks={blocks} reads={reads} budget={budget} \
             us_per_read={:.1} read_bytes_per_read={} read_calls_per_read={:.1}",
            elapsed.as_secs_f64() * 1e6 / reads as f64,
            (rchar_after - rchar) / reads as u64,
            (syscr_after - syscr) as f64 / reads as f64,
        );
    };
    pass("cold");
    pass("warm");
    // Engine caches cold, operating-system page cache warm: the state a
    // long-running daemon reaches after its payload cache loses a block.
    store.cache.write().unwrap().clear();
    pass("engine_cold_os_warm");
    // A full catalog adopts a pack by merging it into its smallest segment.
    let segment_store = store.payload_segment_store().unwrap();
    let victim = references[0];
    let source = segment_store.open_segment(victim.segment_id).unwrap();
    let mut merged_ids: Vec<_> = source.block_ids().collect();
    let incoming = b"cold-read-incoming".to_vec();
    merged_ids.push(BlockId::for_payload(&incoming));
    merged_ids.sort_unstable();
    let merged = segment_store
        .create(Uuid::new_v4(), merged_ids, |id| {
            if id == BlockId::for_payload(&incoming) {
                Ok(incoming.clone())
            } else {
                Ok(segment_store.get_with_handle(&source, id).unwrap().unwrap())
            }
        })
        .unwrap();
    let mut replacement = references.clone();
    replacement[0] = PayloadSegmentReference::new(
        merged.metadata(),
        merged.first_block_id(),
        merged.last_block_id(),
    )
    .unwrap();
    store.verify_payload_segment(&replacement[0]).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(replacement).unwrap())
        .unwrap();
    pass("after_merge_drop");
    drop(store);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Paired real-volume measurement of foreground cold reads through the
/// published catalog location table versus the exact catalog path
/// (docs/TOFUDB_BLOCK_READ_PATH.md, "Published catalog location table").
/// `TOFU_DB_COLD_READ_BENCH_DIR` selects the volume. The verified-index
/// cache holds 29% of the index bytes, the live 2026-11-06 ratio (3.2 GB
/// of about 11 GB). Each pass reads one distinct block per segment in a
/// fixed pseudo-random order, and the two passes read disjoint blocks, so
/// neither warms the other's payload pages; the exact pass runs second
/// and so inherits any page-cache warmth of the shared indexes.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt-in location-table cold-read benchmark; set TOFU_DB_COLD_READ_BENCH_DIR"]
fn published_location_table_cold_read_measurement() {
    let Some(root) = std::env::var_os("TOFU_DB_COLD_READ_BENCH_DIR") else {
        return;
    };
    let env = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let segments = env("TOFU_DB_COLD_READ_BENCH_SEGMENTS", 1_024);
    let blocks = env("TOFU_DB_COLD_READ_BENCH_BLOCKS", 8_192);
    let reads = env("TOFU_DB_COLD_READ_BENCH_READS", 200).min(segments);
    let directory =
        std::path::PathBuf::from(root).join(format!("located-read-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&directory).unwrap();
    let built = std::time::Instant::now();
    let references = {
        let store = BlockStore::initialize(&directory).unwrap();
        full_range_catalog(&store, segments, blocks).0
    };
    let catalog_seconds = built.elapsed().as_secs_f64();
    let index_bytes: usize = references
        .iter()
        .map(|reference| reference.block_count as usize * 48)
        .sum();
    let store = BlockStore::open(&directory).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    store
        .set_segment_index_cache_bytes(index_bytes * 29 / 100)
        .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    let started = std::time::Instant::now();
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let table_build = started.elapsed();
    let (_, table) = store.published_catalog_locations_for_test().unwrap();
    let mut order: Vec<usize> = (0..segments).collect();
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    for index in (1..order.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        order.swap(index, (state % (index as u64 + 1)) as usize);
    }
    order.truncate(reads);
    let io = || {
        let text = std::fs::read_to_string("/proc/self/io").unwrap();
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap()
        };
        (field("rchar:"), field("syscr:"))
    };
    let pass = |label: &str, block_number: usize, exact: bool| {
        set_catalog_locations_disabled_for_test(exact);
        crate::payload_segment::read_path_counters::take();
        let (rchar, syscr) = io();
        let started = std::time::Instant::now();
        for segment_number in &order {
            let bytes = format!("catalog-{segment_number}-{block_number}").into_bytes();
            assert_eq!(store.get(BlockId::for_payload(&bytes)).unwrap(), bytes);
        }
        let elapsed = started.elapsed();
        let (rchar_after, syscr_after) = io();
        let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
        set_catalog_locations_disabled_for_test(false);
        eprintln!(
            "located_read {label} segments={segments} blocks={blocks} reads={reads} \
             us_per_read={:.1} read_bytes_per_read={} read_calls_per_read={:.1} witness_checks_per_read={:.1}",
            elapsed.as_secs_f64() * 1e6 / reads as f64,
            (rchar_after - rchar) / reads as u64,
            (syscr_after - syscr) as f64 / reads as f64,
            witness_checks as f64 / reads as f64,
        );
    };
    eprintln!(
        "located_read setup segments={segments} blocks={blocks} catalog_build_s={catalog_seconds:.1} \
         table_build_ms={} table_bytes={} index_bytes={index_bytes}",
        table_build.as_millis(), table.resident_bytes(),
    );
    pass("located", 1, false);
    pass("exact", 2, true);
    pass("located_again", 3, false);
    drop(table);
    drop(store);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Paired real-volume measurement of concurrent cold packed reads
/// (docs/TOFUDB_BLOCK_READ_PATH.md, "Shared segment read handles"). With
/// the payload cache disabled and a published location table, every read
/// is a located read of a few hot segments by many threads at once, the
/// shape that queued live connection threads on the read-handle cache.
/// Reports throughput and this process's CPU time and context switches
/// (`getrusage`, terminated threads included) per pass.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt-in concurrent packed-read benchmark; set TOFU_DB_COLD_READ_BENCH_DIR"]
fn concurrent_packed_read_measurement() {
    let Some(root) = std::env::var_os("TOFU_DB_COLD_READ_BENCH_DIR") else {
        return;
    };
    let env = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let segments = env("TOFU_DB_COLD_READ_BENCH_SEGMENTS", 256);
    let blocks = env("TOFU_DB_COLD_READ_BENCH_BLOCKS", 4_096);
    let hot = env("TOFU_DB_CONCURRENT_READ_BENCH_HOT_SEGMENTS", 16).clamp(1, segments);
    let threads = env("TOFU_DB_CONCURRENT_READ_BENCH_THREADS", 64);
    let reads = env("TOFU_DB_CONCURRENT_READ_BENCH_READS", 2_000);
    let directory =
        std::path::PathBuf::from(root).join(format!("concurrent-read-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&directory).unwrap();
    let references = {
        let store = BlockStore::initialize(&directory).unwrap();
        full_range_catalog(&store, segments, blocks).0
    };
    let index_bytes: usize = references
        .iter()
        .map(|reference| reference.block_count as usize * 48)
        .sum();
    let store = BlockStore::open(&directory).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    store
        .set_segment_index_cache_bytes(index_bytes * 29 / 100)
        .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let usage = || {
        // SAFETY: getrusage fills the caller-owned structure.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let micros = |time: libc::timeval| time.tv_sec * 1_000_000 + time.tv_usec;
        (
            micros(usage.ru_utime) + micros(usage.ru_stime),
            usage.ru_nvcsw as i64,
            usage.ru_nivcsw as i64,
        )
    };
    let pass = |label: &str| {
        let (cpu, voluntary, involuntary) = usage();
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            for thread in 0..threads {
                let store = &store;
                scope.spawn(move || {
                    let mut state = 0x9e37_79b9_7f4a_7c15_u64
                        ^ (thread as u64 + 1).wrapping_mul(0x2545_f491_4f6c_dd1d);
                    for _ in 0..reads {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        let segment_number = (state % hot as u64) as usize;
                        let block_number = ((state >> 32) % blocks as u64) as usize;
                        let bytes = format!("catalog-{segment_number}-{block_number}").into_bytes();
                        assert_eq!(store.get(BlockId::for_payload(&bytes)).unwrap(), bytes);
                    }
                });
            }
        });
        let elapsed = started.elapsed().as_secs_f64();
        let (cpu_after, voluntary_after, involuntary_after) = usage();
        let total = (threads * reads) as f64;
        eprintln!(
            "concurrent_packed_read {label} segments={segments} blocks={blocks} hot={hot} threads={threads} \
             reads={} reads_per_s={:.0} cpu_us_per_read={:.1} voluntary_switches_per_read={:.2} \
             involuntary_switches_per_read={:.2}",
            threads * reads,
            total / elapsed,
            (cpu_after - cpu) as f64 / total,
            (voluntary_after - voluntary) as f64 / total,
            (involuntary_after - involuntary) as f64 / total,
        );
    };
    pass("first");
    pass("second");
    drop(store);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Real-volume cold lookups after a later catalog publication
/// (docs/TOFUDB_BLOCK_READ_PATH.md, "Packed filter across publications").
/// On a full-range catalog under `TOFU_DB_COLD_READ_BENCH_DIR`, installed
/// and then extended by one verified checkpoint pack, it reports per lookup
/// the wall time, this process's `rchar`/`syscr` deltas and the segment
/// witness checks of cold loose reads, missing-block lookups and dedupe
/// probes of new content. The index budget keeps the 2026-10-28 production
/// ratio of `cold_packed_read_measurement`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt-in cold loose-lookup benchmark; set TOFU_DB_COLD_READ_BENCH_DIR"]
fn cold_loose_lookup_after_publication_measurement() {
    let Some(root) = std::env::var_os("TOFU_DB_COLD_READ_BENCH_DIR") else {
        return;
    };
    let env = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    // The live catalog on 2026-10-31; one more segment still fits the bound.
    let segments = env("TOFU_DB_COLD_READ_BENCH_SEGMENTS", 4_091);
    let blocks = env("TOFU_DB_COLD_READ_BENCH_BLOCKS", 1_024);
    let lookups = env("TOFU_DB_COLD_READ_BENCH_READS", 200);
    let filter_bytes = (blocks * 16).next_power_of_two() / 8;
    let budget = env(
        "TOFU_DB_COLD_READ_BENCH_BUDGET",
        4 * filter_bytes * segments * 29 / 100,
    );
    let directory =
        std::path::PathBuf::from(root).join(format!("cold-loose-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&directory).unwrap();
    let (mut references, _) = {
        let store = BlockStore::initialize(&directory).unwrap();
        full_range_catalog(&store, segments, blocks)
    };
    let io = || {
        let text = std::fs::read_to_string("/proc/self/io").unwrap();
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap()
        };
        (field("rchar:"), field("syscr:"))
    };
    let store = BlockStore::open(&directory).unwrap();
    store.set_cache_capacity_bytes(1 << 30).unwrap();
    store.set_segment_index_cache_bytes(budget).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    let segment_store = store.payload_segment_store().unwrap();
    let packed: BTreeMap<BlockId, Vec<u8>> = (0..blocks)
        .map(|number| {
            let bytes = format!("bench-checkpoint-{number}").into_bytes();
            (BlockId::for_payload(&bytes), bytes)
        })
        .collect();
    let segment = segment_store
        .create(Uuid::new_v4(), packed.keys().copied().collect(), |id| {
            Ok(packed[&id].clone())
        })
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store.verify_payload_segment(&reference).unwrap();
    store
        .note_packed(&packed.keys().copied().collect::<Vec<_>>())
        .unwrap();
    references.push(reference);
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    let loose: Vec<BlockId> = (0..lookups)
        .map(|number| {
            store
                .put(format!("bench-loose-{number}").as_bytes())
                .unwrap()
        })
        .collect();
    store.cache.write().unwrap().clear();
    let pass = |label: &str, run: &mut dyn FnMut()| {
        crate::payload_segment::read_path_counters::take();
        let (rchar, syscr) = io();
        let started = std::time::Instant::now();
        run();
        let elapsed = started.elapsed();
        let (rchar_after, syscr_after) = io();
        let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
        eprintln!(
            "cold_loose_lookup {label} segments={} blocks={blocks} lookups={lookups} budget={budget} \
             us_per_lookup={:.1} read_bytes_per_lookup={} read_calls_per_lookup={:.1} witness_checks_per_lookup={:.1}",
            segments + 1,
            elapsed.as_secs_f64() * 1e6 / lookups as f64,
            (rchar_after - rchar) / lookups as u64,
            (syscr_after - syscr) as f64 / lookups as f64,
            witness_checks as f64 / lookups as f64,
        );
    };
    pass("loose_cold", &mut || {
        for id in &loose {
            assert!(store.get(*id).unwrap().starts_with(b"bench-loose-"));
        }
    });
    pass("missing", &mut || {
        for number in 0..lookups {
            let id = BlockId::for_payload(format!("bench-missing-{number}").as_bytes());
            assert_eq!(store.get(id).unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    });
    pass("dedupe_new", &mut || {
        for number in 0..lookups {
            assert!(
                store
                    .put_deferred(format!("bench-dedupe-{number}").as_bytes())
                    .unwrap()
                    .1
            );
        }
    });
    drop(store);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Real-volume measurement for the traversal reader (docs/TOFUDB_BLOCK_READ_PATH.md,
/// "Catalog location table for whole-store passes"). On a full-range
/// catalog under `TOFU_DB_TRAVERSAL_BENCH_DIR` it reports, per block and
/// with this process's `rchar`/`syscr`: cold exact-path reads of one block
/// per segment, the location-table build, and cold located reads of other
/// blocks of the same segments. The index cache budget keeps the 2026-10-28
/// production ratio of `cold_packed_read_measurement`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt-in traversal-reader benchmark; set TOFU_DB_TRAVERSAL_BENCH_DIR"]
fn traversal_reader_measurement() {
    let Some(root) = std::env::var_os("TOFU_DB_TRAVERSAL_BENCH_DIR") else {
        return;
    };
    let env = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let segments = env("TOFU_DB_TRAVERSAL_BENCH_SEGMENTS", 256);
    let blocks = env("TOFU_DB_TRAVERSAL_BENCH_BLOCKS", 8_192);
    let filter_bytes = (blocks * 16).next_power_of_two() / 8;
    let budget = 4 * filter_bytes * segments * 29 / 100;
    let directory =
        std::path::PathBuf::from(root).join(format!("traversal-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&directory).unwrap();
    let (references, _) = {
        let store = BlockStore::initialize(&directory).unwrap();
        full_range_catalog(&store, segments, blocks)
    };
    let io = || {
        let text = std::fs::read_to_string("/proc/self/io").unwrap();
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap()
        };
        (field("rchar:"), field("syscr:"))
    };
    let store = BlockStore::open(&directory).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    store.set_segment_index_cache_bytes(budget).unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    let probes = |block_number: usize| -> Vec<BlockId> {
        (0..segments)
            .map(|segment_number| {
                BlockId::for_payload(format!("catalog-{segment_number}-{block_number}").as_bytes())
            })
            .collect()
    };
    let report = |label: &str, count: usize, run: &mut dyn FnMut()| {
        let (rchar, syscr) = io();
        let started = std::time::Instant::now();
        run();
        let elapsed = started.elapsed();
        let (rchar_after, syscr_after) = io();
        eprintln!(
            "traversal_reader {label} segments={segments} blocks={blocks} count={count} budget={budget} \
             us_per_item={:.1} read_bytes_per_item={} read_calls_per_item={:.1}",
            elapsed.as_secs_f64() * 1e6 / count as f64,
            (rchar_after - rchar) / count as u64,
            (syscr_after - syscr) as f64 / count as f64,
        );
    };
    let exact = probes(blocks / 4);
    report("exact_cold_block", exact.len(), &mut || {
        for id in &exact {
            assert!(store.get_traversal(*id).unwrap().starts_with(b"catalog-"));
        }
    });
    let mut reader = None;
    report("table_build_segment", segments, &mut || {
        reader = Some(store.traversal_reader(|| Ok(())).unwrap());
    });
    let reader = reader.unwrap();
    let located = probes(3 * blocks / 4);
    report("located_cold_block", located.len(), &mut || {
        for id in &located {
            assert!(reader.get(*id).unwrap().starts_with(b"catalog-"));
        }
    });
    report("located_repeat_block", located.len(), &mut || {
        for id in &located {
            assert!(reader.get(*id).unwrap().starts_with(b"catalog-"));
        }
    });
    eprintln!(
        "traversal_reader table_bytes={}",
        reader.location_table_shape().2
    );
    drop(reader);
    drop(store);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Paired measurement for the block payload cache budget and catalog
/// invalidation (docs/TOFUDB_BLOCK_READ_PATH.md). Deterministic VFS:
/// a miss is exactly one payload read reaching the filesystem layer.
#[test]
#[ignore = "opt-in block-cache working-set benchmark across 160 segments"]
fn block_cache_working_set_measurement() {
    let segments_total = 160_u8;
    let blocks_per_segment = 1_024_usize;
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let segment_store = store.payload_segment_store().unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut references = Vec::new();
    let mut catalog_ids = Vec::new();
    for segment_number in 0..segments_total {
        let payloads: std::collections::BTreeMap<BlockId, Vec<u8>> = (0..blocks_per_segment)
            .map(|block_number| {
                let mut bytes = vec![0_u8; 2_048];
                for chunk in bytes.chunks_mut(8) {
                    chunk.copy_from_slice(&next().to_le_bytes()[..chunk.len()]);
                }
                bytes[..8].copy_from_slice(
                    &((segment_number as u64) << 32 | block_number as u64).to_le_bytes(),
                );
                (BlockId::for_payload(&bytes), bytes)
            })
            .collect();
        let mut segment_id = [0_u8; 16];
        segment_id[0] = 0xb0;
        segment_id[15] = segment_number;
        let segment = segment_store
            .create(
                Uuid::from_bytes(segment_id),
                payloads.keys().copied().collect(),
                |id| Ok(payloads[&id].clone()),
            )
            .unwrap();
        references.push(
            PayloadSegmentReference::new(
                segment.metadata(),
                segment.first_block_id(),
                segment.last_block_id(),
            )
            .unwrap(),
        );
        if segment_number + 1 < segments_total {
            catalog_ids.extend(payloads.keys().copied());
        }
    }
    let initial = references[..references.len() - 1].to_vec();
    store
        .install_payload_manifest(PayloadManifest::new(initial).unwrap())
        .unwrap();
    store.set_cache_capacity_bytes(1 << 30).unwrap();
    let payload_reads = |vfs: &DeterministicVfs| {
        vfs.trace()
            .unwrap()
            .iter()
            .filter(|operation| **operation == Operation::Read)
            .count()
    };
    let mut pass = |store: &BlockStore, reads: usize| -> (usize, std::time::Duration) {
        vfs.arm_fault(None).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..reads {
            let id = catalog_ids[(next() % catalog_ids.len() as u64) as usize];
            assert_eq!(store.get(id).unwrap().len(), 2_048);
        }
        (payload_reads(&vfs), started.elapsed())
    };
    let (warm_misses, _) = pass(&store, catalog_ids.len());
    let (steady_misses, steady_elapsed) = pass(&store, 200_000);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();
    let (after_addition_misses, after_elapsed) = pass(&store, 200_000);
    eprintln!(
        "block_cache_working_set blocks={} warm_reads={} warm_misses={} steady_reads=200000 steady_misses={} \
         steady_us_per_read={:.2} after_catalog_addition_misses={} after_us_per_read={:.2}",
        catalog_ids.len(),
        catalog_ids.len(),
        warm_misses,
        steady_misses,
        steady_elapsed.as_secs_f64() * 1e6 / 200_000.0,
        after_addition_misses,
        after_elapsed.as_secs_f64() * 1e6 / 200_000.0,
    );
}

#[test]
fn packed_filter_rebuild_before_batch_publication_cannot_hide_durable_blocks() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let make = |payload: &[u8]| {
        let id = BlockId::for_payload(payload);
        let segment = store
            .payload_segment_store()
            .unwrap()
            .create(Uuid::new_v4(), vec![id], |_| Ok(payload.to_vec()))
            .unwrap();
        let reference = PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )
        .unwrap();
        (id, reference)
    };
    let (base_id, base) = make(b"published base");
    store
        .install_payload_manifest(PayloadManifest::new(vec![base]).unwrap())
        .unwrap();
    let (future_id, future) = make(b"durable batch awaiting catalog publication");
    // History promotion builds several segments before its atomic publish.
    // A saturation rebuild sees only the old catalog, losing early hints.
    store.verify_payload_segment(&future).unwrap();
    store.note_packed(&[future_id]).unwrap();
    let mut filler = 0_u64;
    while !store.packed_filter.read().unwrap().saturated() {
        filler += 1;
        store
            .note_packed(&[BlockId::for_payload(&filler.to_le_bytes())])
            .unwrap();
    }
    // Callers note packed IDs inside their authority hold: a saturated
    // filter is rebuilt by `build_packed_filter`, off the mutex, never here.
    crate::payload_segment::read_path_counters::take_index_work();
    store.note_packed(&[base_id]).unwrap();
    assert_eq!(
        crate::payload_segment::read_path_counters::take_index_work().0,
        0,
        "note_packed rescanned the catalog"
    );
    assert!(
        store.build_packed_filter(|| Ok(())).unwrap(),
        "a saturated filter is rebuilt"
    );
    assert!(
        !store.packed_filter.read().unwrap().may_contain(future_id),
        "the regression needs a dropped unpublished hint"
    );
    assert!(
        !store.packed_filter.read().unwrap().covers_segment(&future),
        "the rebuild must forget what it dropped"
    );
    store
        .install_payload_manifest(PayloadManifest::new(vec![base, future]).unwrap())
        .unwrap();
    assert!(
        store.has_catalogued_payload_block(future_id).unwrap(),
        "a stale filter must never disprove membership in a new catalog"
    );
    assert_eq!(
        store.get(future_id).unwrap(),
        b"durable batch awaiting catalog publication"
    );
    // The install re-read the one segment the rebuild dropped, so negative
    // answers cover the new catalog again.
    assert!(store.filter_covers_installed_catalog(&store.packed_filter.read().unwrap()));
    assert!(store.packed_filter.read().unwrap().may_contain(future_id));
}

#[test]
fn packed_filter_has_no_false_negatives_and_bounded_false_positives() {
    let mut filter = PackedBlockFilter::with_capacity(1_000);
    let mut packed = Vec::new();
    for index in 0..1_000_u64 {
        let id = BlockId::for_payload(format!("packed-{index}").as_bytes());
        filter.insert(id);
        packed.push(id);
    }
    for id in &packed {
        assert!(filter.may_contain(*id));
    }
    let mut false_positives = 0;
    for index in 0..10_000_u64 {
        let id = BlockId::for_payload(format!("fresh-{index}").as_bytes());
        if filter.may_contain(id) {
            false_positives += 1;
        }
    }
    assert!(
        false_positives < 100,
        "false-positive rate above 1%: {false_positives}"
    );
}

/// Saturation counts distinct blocks, so every publication can re-insert
/// the whole segments it adds (merged copies re-home blocks the filter
/// already holds) without triggering early full-catalog rebuilds.
#[test]
fn packed_filter_reports_saturation_only_at_capacity() {
    let mut filter = PackedBlockFilter::with_capacity(0);
    assert!(!filter.saturated());
    let capacity = filter.capacity_blocks as u64;
    assert!(capacity as usize >= PACKED_FILTER_MIN_BITS / PACKED_FILTER_BITS_PER_BLOCK);
    let id = |index: u64| BlockId::for_payload(&index.to_le_bytes());
    for index in 0..capacity - 1 {
        filter.insert(id(index));
    }
    for index in 0..capacity - 1 {
        filter.insert(id(index));
    }
    assert!(!filter.saturated(), "re-inserting held blocks added load");
    let mut next = capacity - 1;
    while !filter.saturated() {
        filter.insert(id(next));
        next += 1;
    }
    // Only distinct blocks whose bits were all set already (filter false
    // positives, rare at this load) leave the count unchanged.
    assert!(
        next - capacity < capacity / 1000,
        "{} distinct inserts did not count",
        next - capacity
    );
}

#[test]
fn packed_filter_coverage_records_are_bounded_by_one_catalog() {
    let mut filter = PackedBlockFilter::with_capacity(0);
    let reference = |number: usize| {
        let mut segment_id = [0x7e_u8; 16];
        segment_id[..8].copy_from_slice(&(number as u64).to_be_bytes());
        let id = BlockId::for_payload(format!("coverage-{number}").as_bytes());
        (
            PayloadSegmentReference {
                segment_id: Uuid::from_bytes(segment_id),
                shard: 0,
                block_count: 1,
                payload_bytes: 1,
                file_bytes: 1,
                first_block_id: id,
                last_block_id: id,
            },
            id,
        )
    };
    let bound = crate::payload_manifest::MAX_PAYLOAD_SEGMENTS;
    for number in 0..bound + 3 {
        let (reference, id) = reference(number);
        filter.cover_segment(&reference, std::iter::once(id));
    }
    assert_eq!(filter.uncatalogued_segments.len(), bound);
    assert_eq!(filter.covered_segments.len(), bound);
    let (forgotten, forgotten_id) = reference(0);
    assert!(
        !filter.covers_segment(&forgotten),
        "the oldest unpublished record is forgotten"
    );
    assert!(
        filter.may_contain(forgotten_id),
        "forgetting a record never removes its bits"
    );
    // Installing a catalog keeps its records, drops the records of
    // segments it no longer references and keeps pending ones.
    let installed: HashSet<Uuid> = (3..=4)
        .map(|number| reference(number).0.segment_id)
        .collect();
    filter.retain_catalog(&installed);
    assert!(filter.covers_segment(&reference(3).0) && filter.covers_segment(&reference(4).0));
    assert_eq!(
        (
            filter.uncatalogued_segments.len(),
            filter.covered_segments.len()
        ),
        (bound - 2, bound)
    );
    filter.retain_catalog(&HashSet::from([reference(5).0.segment_id]));
    assert!(
        !filter.covers_segment(&reference(3).0),
        "a dropped segment keeps no coverage record"
    );
    assert!(
        filter.covers_segment(&reference(bound + 2).0),
        "a pending segment keeps its record"
    );
    assert_eq!(
        (
            filter.uncatalogued_segments.len(),
            filter.covered_segments.len()
        ),
        (bound - 3, bound - 2)
    );
    // An unbuilt filter records nothing: it holds no bits yet.
    let mut unbuilt = PackedBlockFilter::empty();
    let (reference, id) = reference(7);
    unbuilt.cover_segment(&reference, std::iter::once(id));
    assert!(unbuilt.covered_segments.is_empty() && !unbuilt.covers_segment(&reference));
}

#[test]
fn packed_membership_checks_exact_indexes_after_filter_hits() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let mut payloads = [
        b"membership-a".to_vec(),
        b"membership-b".to_vec(),
        b"membership-c".to_vec(),
    ];
    payloads.sort_by_key(|payload| BlockId::for_payload(payload));
    let ids = payloads
        .iter()
        .map(|payload| store.put(payload).unwrap())
        .collect::<Vec<_>>();
    let packed_ids = vec![ids[0], ids[2]];
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), packed_ids.clone(), |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    store.remove_blocks(&packed_ids).unwrap();
    assert!(store.has_catalogued_payload_block(ids[0]).unwrap());
    assert!(store.has_catalogued_payload_block(ids[2]).unwrap());
    // A filter may retain bits from a publication that did not become
    // current. The loose middle ID also lies inside the catalog range.
    store.note_packed(&[ids[1]]).unwrap();
    assert!(store.packed_filter_may_contain(ids[1]).unwrap());
    assert!(!store.has_catalogued_payload_block(ids[1]).unwrap());
    assert_eq!(store.get(ids[1]).unwrap(), payloads[1]);
    let missing = BlockId::for_payload(b"membership-never-written");
    assert!(!store.packed_filter_may_contain(missing).unwrap());
    vfs.arm_fault(None).unwrap();
    assert!(!store.has_catalogued_payload_block(missing).unwrap());
    assert!(vfs.trace().unwrap().is_empty());
}

#[test]
fn blob_staging_avoids_loose_miss_io_and_reuses_verified_packed_content() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"blob content carried by WAL";
    vfs.arm_fault(None).unwrap();
    let (id, carried) = store.put_deferred_blob(payload).unwrap();
    assert!(carried);
    assert!(vfs.trace().unwrap().is_empty());
    store.flush_pending().unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    vfs.arm_fault(None).unwrap();
    assert_eq!(store.put_deferred_blob(payload).unwrap(), (id, true));
    assert!(vfs.trace().unwrap().is_empty());
    store.flush_pending().unwrap();
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    assert_eq!(store.put_deferred_blob(payload).unwrap(), (id, false));
    assert!(store.pending_payload(id).unwrap().is_none());
    assert_eq!(store.get(id).unwrap(), payload);
}

#[test]
fn dedupe_probe_stages_on_unconfirmed_filter_hit() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let packed_payload = b"packed-for-filter-hit".to_vec();
    let packed_id = store.put(&packed_payload).unwrap();
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![packed_id], |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[packed_id]).unwrap();
    // A stale filter bit (or plain bloom false positive) claims a block
    // that no segment index and no loose file actually holds. The write
    // path must not trust that claim: staging is idempotent, a missing
    // block is not.
    let fresh_payload = b"fresh-filter-misclaim".to_vec();
    let fresh_id = BlockId::for_payload(&fresh_payload);
    store.note_packed(&[fresh_id]).unwrap();
    assert!(store.packed_filter_definitely_contains(fresh_id).unwrap());
    assert!(matches!(
        store.probe_dedupe(fresh_id).unwrap(),
        DedupeProbe::Missing
    ));
    let (staged_id, staged) = store.put_deferred(&fresh_payload).unwrap();
    assert_eq!(staged_id, fresh_id);
    assert!(staged, "unconfirmed filter hit must restage the payload");
    store.flush_pending().unwrap();
    assert_eq!(store.get(fresh_id).unwrap(), fresh_payload);
}

#[test]
fn stale_candidate_snapshot_converges_after_segment_retirement() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"stale-snapshot-converges".to_vec();
    let id = store.put(&payload).unwrap();
    // Pack the block into the first catalog generation.
    let first = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
        .unwrap();
    let first_reference = PayloadSegmentReference::new(
        first.metadata(),
        first.first_block_id(),
        first.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![first_reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    // The reader copies its candidate snapshot here.
    let snapshot = store.payload_segment_candidates(id).unwrap();
    assert_eq!(snapshot, vec![first_reference]);
    // A publication replaces the segment and retires the snapshot's
    // source before the reader's open: exactly the pack-adoption and
    // segment-GC ordering (install first, reclaim second).
    let second = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
        .unwrap();
    let second_reference = PayloadSegmentReference::new(
        second.metadata(),
        second.first_block_id(),
        second.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![second_reference]).unwrap())
        .unwrap();
    store
        .payload_segment_store()
        .unwrap()
        .remove_segment(first_reference.segment_id)
        .unwrap();
    // Probing the stale snapshot converges through the fresh view
    // instead of surfacing the transient race as durable corruption.
    assert_eq!(
        store.get_from_snapshot_candidates(id, &snapshot).unwrap(),
        Some(payload.clone())
    );
    // Both first-probe call sites share the convergence, and the plain
    // read path is unaffected.
    assert!(matches!(
        store.probe_dedupe(id).unwrap(),
        DedupeProbe::Present(_)
    ));
    assert_eq!(store.get(id).unwrap(), payload);
}

#[test]
fn stale_candidate_snapshot_converges_to_a_later_segment() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"joins-after-snapshot".to_vec();
    let id = store.put(&payload).unwrap();
    // Snapshot before any catalog names the block.
    let snapshot = store.payload_segment_candidates(id).unwrap();
    assert!(snapshot.is_empty());
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    // A block that joined the catalog after the snapshot resolves
    // through the fresh view instead of reading as missing.
    assert_eq!(
        store.get_from_snapshot_candidates(id, &snapshot).unwrap(),
        Some(payload)
    );
}

#[test]
fn unchanged_catalog_keeps_missing_segment_corruption() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"missing-segment-stays-corruption".to_vec();
    let id = store.put(&payload).unwrap();
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    let snapshot = store.payload_segment_candidates(id).unwrap();
    // The catalog still names the segment when its file disappears:
    // durable corruption, not a publication race — the integrity fence
    // must not soften.
    store
        .payload_segment_store()
        .unwrap()
        .remove_segment(reference.segment_id)
        .unwrap();
    let error = store
        .get_from_snapshot_candidates(id, &snapshot)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("missing segment"));
    assert_eq!(
        store.get(id).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn deferred_retirement_keeps_stale_snapshots_resolvable_until_sweep() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"parked-segment-stays-readable".to_vec();
    let id = store.put(&payload).unwrap();
    let first = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
        .unwrap();
    let first_reference = PayloadSegmentReference::new(
        first.metadata(),
        first.first_block_id(),
        first.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![first_reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    // The reader's pre-publication snapshot.
    let snapshot = store.payload_segment_candidates(id).unwrap();
    assert_eq!(snapshot, vec![first_reference]);
    // Publish the replacement, then park the retired source.
    let second = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
        .unwrap();
    let second_reference = PayloadSegmentReference::new(
        second.metadata(),
        second.first_block_id(),
        second.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![second_reference]).unwrap())
        .unwrap();
    let parked_bytes = store
        .payload_segment_store()
        .unwrap()
        .defer_segment_retirement(first_reference.segment_id)
        .unwrap();
    assert_eq!(parked_bytes, first_reference.file_bytes);
    // The stale snapshot resolves against the parked file directly —
    // no changed-view retry, no integrity fence.
    assert_eq!(
        store
            .get_from_payload_segment_references(id, &snapshot)
            .unwrap(),
        Some(payload.clone())
    );
    assert!(store
        .protected_segment_ids()
        .unwrap()
        .contains(&first_reference.segment_id));
    // The time floor holds the park; an unexpired floor reclaims nothing.
    let reclaimed = store
        .payload_segment_store()
        .unwrap()
        .sweep_deferred_retirement_with(std::time::Duration::from_secs(3600))
        .unwrap();
    assert_eq!(reclaimed, 0);
    assert_eq!(
        store
            .get_from_payload_segment_references(id, &snapshot)
            .unwrap(),
        Some(payload.clone())
    );
    // Once the floor expires the sweep unlinks; the stale snapshot then
    // converges through the changed-view retry (the 2026-09-21 fix),
    // so reads never fence either way.
    let reclaimed = store
        .payload_segment_store()
        .unwrap()
        .sweep_deferred_retirement_with(std::time::Duration::ZERO)
        .unwrap();
    assert_eq!(reclaimed, parked_bytes);
    assert!(store
        .payload_segment_store()
        .unwrap()
        .deferred_retirement_ids()
        .unwrap()
        .is_empty());
    assert_eq!(
        store.get_from_snapshot_candidates(id, &snapshot).unwrap(),
        Some(payload)
    );
}

#[test]
fn deferred_retirement_overflow_reclaims_oldest_immediately() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let segment_store = store.payload_segment_store().unwrap();
    let mut ids = Vec::new();
    for index in 0..(crate::payload_segment::MAX_DEFERRED_RETIREMENTS + 1) {
        let payload = format!("overflow-park-{index}").into_bytes();
        let block_id = store.put(&payload).unwrap();
        let segment = segment_store
            .create(Uuid::new_v4(), vec![block_id], |id| store.get(id))
            .unwrap();
        segment_store
            .defer_segment_retirement(segment.metadata().segment_id)
            .unwrap();
        ids.push((segment.metadata().segment_id, segment.metadata().file_bytes));
    }
    // The bound holds: the oldest park was physically reclaimed, the
    // remaining entries stay parked.
    let parked = segment_store.deferred_retirement_ids().unwrap();
    assert_eq!(
        parked.len(),
        crate::payload_segment::MAX_DEFERRED_RETIREMENTS
    );
    assert!(!parked.contains(&ids[0].0));
    assert_eq!(
        segment_store.remove_segment(ids[0].0).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    // Everything still parked sweeps cleanly.
    let reclaimed = segment_store
        .sweep_deferred_retirement_with(std::time::Duration::ZERO)
        .unwrap();
    let expected: u64 = ids[1..].iter().map(|(_, bytes)| *bytes).sum();
    assert_eq!(reclaimed, expected);
    assert!(segment_store.deferred_retirement_ids().unwrap().is_empty());
}

#[test]
fn carried_recovery_reuses_verified_packs_but_not_filter_false_positives() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"durable-packed-recovery";
    let id = store.put(payload).unwrap();
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    store.remove_blocks(&[id]).unwrap();
    assert_eq!(store.restore_carried(payload).unwrap(), id);
    assert!(store.pending_payload(id).unwrap().is_none());
    let missing = b"carried-only-recovery";
    let missing_id = BlockId::for_payload(missing);
    store.note_packed(&[missing_id]).unwrap();
    assert_eq!(store.restore_carried(missing).unwrap(), missing_id);
    assert_eq!(
        store
            .pending_payload(missing_id)
            .unwrap()
            .unwrap()
            .as_slice(),
        missing
    );
}

#[test]
fn carried_recovery_lookup_repairs_invalid_files_but_propagates_io_errors() {
    for kind in [
        io::ErrorKind::InvalidData,
        io::ErrorKind::NotFound,
        io::ErrorKind::Interrupted,
    ] {
        let vfs = DeterministicVfs::new(None);
        let store = simulated_store(&vfs);
        let payload = b"WAL remains the repair authority";
        let id = BlockId::for_payload(payload);
        let segment = store
            .payload_segment_store()
            .unwrap()
            .create(Uuid::new_v4(), vec![id], |_| Ok(payload.to_vec()))
            .unwrap();
        let reference = PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )
        .unwrap();
        store
            .install_recovery_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
            .unwrap();
        let mut lookup = store
            .prepare_carried_recovery(BTreeSet::from([id]))
            .unwrap();
        assert!(lookup.complete);
        assert_eq!(
            lookup.locations[&id].0.map(|(located, _)| located),
            Some(reference)
        );
        vfs.arm_fault(Some(FaultRule {
            operation_number: 1,
            action: FaultAction::ErrorBefore(kind),
        }))
        .unwrap();
        let result = store.restore_carried_with_lookup(payload, &mut lookup);
        assert!(
            !vfs.trace().unwrap().is_empty(),
            "fault must actually be reached"
        );
        if kind == io::ErrorKind::Interrupted {
            assert_eq!(result.unwrap_err().kind(), kind);
            assert!(!lookup.locations[&id].1);
            assert!(store.pending_payload(id).unwrap().is_none());
        } else {
            assert_eq!(result.unwrap(), id);
            assert_eq!(
                store.pending_payload(id).unwrap().unwrap().as_slice(),
                payload
            );
        }
    }
}

#[test]
fn carried_recovery_covers_every_wal_reference_beyond_the_old_location_cap() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let ids: BTreeSet<_> = (0_usize..=65_536)
        .map(|i| BlockId::for_payload(&i.to_le_bytes()))
        .collect();
    let lookup = store.prepare_carried_recovery(ids.clone()).unwrap();
    assert_eq!(
        lookup.locations.keys().copied().collect::<BTreeSet<_>>(),
        ids
    );
}

#[test]
fn overlapping_segment_catalog_skips_verified_negative_indexes() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let mut references = Vec::new();
    let mut target = None;
    for segment_number in 0..64 {
        let payloads: std::collections::BTreeMap<_, _> = (0..32)
            .map(|block_number| {
                let bytes = format!("catalog-{segment_number}-{block_number}").into_bytes();
                (BlockId::for_payload(&bytes), bytes)
            })
            .collect();
        if segment_number == 0 {
            let (id, bytes) = payloads.iter().nth(16).unwrap();
            target = Some((*id, bytes.clone()));
        }
        let segment = store
            .payload_segment_store()
            .unwrap()
            .create(Uuid::new_v4(), payloads.keys().copied().collect(), |id| {
                Ok(payloads[&id].clone())
            })
            .unwrap();
        references.push(
            PayloadSegmentReference::new(
                segment.metadata(),
                segment.first_block_id(),
                segment.last_block_id(),
            )
            .unwrap(),
        );
    }
    let manifest = PayloadManifest::new(references).unwrap();
    store.install_payload_manifest(manifest.clone()).unwrap();
    let (id, bytes) = target.unwrap();
    // A freshly published segment has never served a payload read. Its
    // already-required verification must seed the next launch's hints.
    let reference = manifest
        .segments
        .iter()
        .find(|reference| {
            store
                .payload_segment_store()
                .unwrap()
                .open_segment(reference.segment_id)
                .unwrap()
                .contains(id)
        })
        .unwrap();
    store.verify_payload_segment(reference).unwrap();
    store.save_read_hints().unwrap();
    let first_open = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone())).unwrap();
    first_open
        .install_recovery_payload_manifest(manifest.clone())
        .unwrap();
    vfs.arm_fault(None).unwrap();
    assert_eq!(first_open.get(id).unwrap(), bytes);
    let publication_opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|op| **op == Operation::Open)
        .count();
    assert!(
        publication_opens <= 2,
        "new pack required {publication_opens} opens before its first read"
    );
    assert!(store.payload_segment_candidates(id).unwrap().len() <= 2);
    vfs.arm_fault(None).unwrap();
    assert_eq!(
        store.get_from_payload_segments(id).unwrap(),
        Some(bytes.clone())
    );
    let opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Open)
        .count();
    assert!(opens < 12, "negative segment probes reopened {opens} files");
    store.save_read_hints().unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone())).unwrap();
    reopened
        .install_recovery_payload_manifest(manifest.clone())
        .unwrap();
    vfs.arm_fault(None).unwrap();
    assert_eq!(reopened.get(id).unwrap(), bytes);
    let opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Open)
        .count();
    assert!(
        opens <= 2,
        "persisted point-read hint reopened {opens} segments"
    );
    // A validly encoded hint that names a wrong but current segment must
    // fall back to the actual payload, not claim absence or return bytes.
    let wrong = manifest
        .segments
        .iter()
        .find(|reference| {
            reference.may_contain(id)
                && reopened
                    .payload_segment_store()
                    .unwrap()
                    .open_segment(reference.segment_id)
                    .unwrap()
                    .get(id)
                    .unwrap()
                    .is_none()
        })
        .unwrap();
    reopened
        .read_hints
        .write()
        .unwrap()
        .remember(id, wrong.segment_id);
    reopened.cache.write().unwrap().clear();
    assert_eq!(reopened.get(id).unwrap(), bytes);
    store.set_segment_index_cache_bytes(0).unwrap();
    assert!(store.payload_segment_candidates(id).unwrap().len() > 50);
    assert_eq!(
        store.get_from_payload_segments(id).unwrap(),
        Some(bytes.clone())
    );
    let missing_payload = b"WAL-only block";
    let missing_id = BlockId::for_payload(missing_payload);
    vfs.arm_fault(None).unwrap();
    let mut lookup = store
        .prepare_carried_recovery(BTreeSet::from([id, missing_id]))
        .unwrap();
    let catalog_opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Open)
        .count();
    // Segments read earlier keep idle handles, so recovery may open fewer.
    assert!(
        catalog_opens <= 64,
        "recovery must read each verified segment index only once"
    );
    assert!(lookup.complete);
    assert!(lookup.locations[&id].0.is_some());
    vfs.arm_fault(None).unwrap();
    assert_eq!(store.get_for_recovery(id, &lookup).unwrap(), bytes);
    let recovery_opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Open)
        .count();
    assert!(
        recovery_opens <= 2,
        "known recovery location reopened {recovery_opens} segments"
    );
    assert!(lookup.locations[&missing_id].0.is_none());
    vfs.arm_fault(None).unwrap();
    assert_eq!(
        store
            .restore_carried_with_lookup(&bytes, &mut lookup)
            .unwrap(),
        id
    );
    assert!(store.pending_payload(id).unwrap().is_none());
    vfs.arm_fault(None).unwrap();
    assert_eq!(
        store
            .restore_carried_with_lookup(&bytes, &mut lookup)
            .unwrap(),
        id
    );
    assert_eq!(
        store
            .restore_carried_with_lookup(missing_payload, &mut lookup)
            .unwrap(),
        missing_id
    );
    assert!(
        vfs.trace().unwrap().is_empty(),
        "verified and WAL-only blocks must not rescan the catalog"
    );
}

#[test]
fn packed_filter_gates_segment_scans_without_hiding_packed_blocks() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let pack = |store: &BlockStore, payload: &[u8]| {
        let id = BlockId::for_payload(payload);
        store
            .stage_pending_payload(id, Cow::Borrowed(payload))
            .unwrap();
        let segment = store
            .payload_segment_store()
            .unwrap()
            .create(Uuid::new_v4(), vec![id], |block_id| store.get(block_id))
            .unwrap();
        store.retire_staged_payloads(&BTreeSet::from([id])).unwrap();
        let reference = PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )
        .unwrap();
        (id, reference)
    };
    let (first_id, first_reference) = pack(&store, b"packed payload one");
    store
        .install_payload_manifest(PayloadManifest::new(vec![first_reference]).unwrap())
        .unwrap();

    // A fresh probe with a built filter provably misses every segment:
    // no segment file may be opened for it.
    let opens_before = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Open)
        .count();
    let missing = BlockId::for_payload(b"never written");
    assert_eq!(
        store.get(missing).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let opens_after = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Open)
        .count();
    assert_eq!(opens_before, opens_after);

    // The packed block itself keeps no loose file; it must resolve
    // through the filter-hit path.
    assert_eq!(store.get(first_id).unwrap(), b"packed payload one");

    // Blocks packed after the first install rely on note_packed
    // registration; without it the gate would hide them entirely.
    let (second_id, second_reference) = pack(&store, b"packed payload two");
    store.note_packed(&[second_id]).unwrap();
    store
        .install_payload_manifest(
            PayloadManifest::new(vec![first_reference, second_reference]).unwrap(),
        )
        .unwrap();
    assert_eq!(store.get(second_id).unwrap(), b"packed payload two");
}

#[test]
fn owned_staging_reuses_exact_allocations_and_bounds_retained_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let payload = vec![23; 4096];
    let allocation = payload.as_ptr();
    let (id, pending) = store.put_deferred_fresh_owned(payload).unwrap();
    assert!(pending);
    let retained = store.pending_payload(id).unwrap().unwrap();
    assert_eq!(retained.as_ptr(), allocation);
    assert_eq!(retained.capacity(), retained.len());
    let mut excess_capacity = Vec::with_capacity(64 * 1024);
    excess_capacity.extend_from_slice(&vec![24; 4096]);
    let (second, _) = store.put_deferred_fresh_owned(excess_capacity).unwrap();
    let second_payload = store.pending_payload(second).unwrap().unwrap();
    assert_eq!(second_payload.capacity(), second_payload.len());
    assert_eq!(
        store.put_deferred_fresh_owned(vec![23; 4096]).unwrap(),
        (id, true)
    );
    assert_eq!(
        store.pending_payload(id).unwrap().unwrap().as_ptr(),
        allocation
    );
    assert_eq!(store.blocks_staged.load(Ordering::Relaxed), 2);
    assert_eq!(
        store
            .put_deferred_fresh_owned(vec![0; MAX_BLOCK_BYTES + 1])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(store.blocks_staged.load(Ordering::Relaxed), 2);
    store.flush_pending().unwrap();
    assert_eq!(store.put_deferred(&vec![23; 4096]).unwrap(), (id, false));
    assert!(store.pending_payload(id).unwrap().is_none());
}

#[test]
fn prepared_publication_keeps_identity_and_allocation_through_rotation_and_dedup() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let mut original = vec![37; 128 * 1024];
    let prepared = PreparedBlockSource::new(&original).unwrap().capture();
    let identity = BlockId::for_payload(&original);
    let allocation = prepared.shared();
    original[0] = 99;
    let mut changed_reader = prepared.shared();
    Arc::make_mut(&mut changed_reader)[1] = 98;
    assert_ne!(changed_reader.as_ptr(), allocation.as_ptr());
    assert_eq!(
        store.put_deferred_prepared(&prepared).unwrap(),
        (identity, true)
    );
    assert!(Arc::ptr_eq(
        &store.pending_payload(identity).unwrap().unwrap(),
        &allocation
    ));
    assert_eq!(store.get(identity).unwrap(), vec![37; 128 * 1024]);
    store.rotate_pending_for_rotation().unwrap();
    assert_eq!(
        store.put_deferred_prepared(&prepared).unwrap(),
        (identity, true)
    );
    assert!(Arc::ptr_eq(
        &store.pending_payload(identity).unwrap().unwrap(),
        &allocation
    ));
    assert_eq!(store.blocks_staged.load(Ordering::Relaxed), 1);
    store.restore_rotation_pending().unwrap();
    store.flush_pending().unwrap();
    // Blob publication deliberately carries an optional loose duplicate
    // again; only a verified cached/packed copy suppresses WAL carrying.
    assert_eq!(
        store.put_deferred_prepared(&prepared).unwrap(),
        (identity, true)
    );
    assert!(Arc::ptr_eq(
        &store.pending_payload(identity).unwrap().unwrap(),
        &allocation
    ));
    store.flush_pending().unwrap();
    store.set_cache_capacity_bytes(256 * 1024).unwrap();
    assert_eq!(store.get(identity).unwrap(), vec![37; 128 * 1024]);
    assert_eq!(
        store.put_deferred_prepared(&prepared).unwrap(),
        (identity, false)
    );
    assert!(store.pending_payload(identity).unwrap().is_none());
    assert_eq!(store.get(identity).unwrap(), vec![37; 128 * 1024]);
    assert!(
        matches!(PreparedBlockSource::new(&vec![0; MAX_BLOCK_BYTES + 1]), Err(error) if error.kind() == io::ErrorKind::InvalidInput)
    );
}

#[test]
fn fresh_prepared_publication_keeps_the_captured_arc_and_fresh_semantics() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let original = Arc::new(vec![37; 4096]);
    let expected = BlockId::for_payload(&original);
    let captured = PreparedBlockSource::capture_shared(Arc::clone(&original)).unwrap();
    assert!(Arc::ptr_eq(&captured.shared(), &original));
    let mut changed = Arc::clone(&original);
    Arc::make_mut(&mut changed)[0] = 99;
    assert_ne!(BlockId::for_payload(&changed), expected);
    assert_eq!(
        store.put_deferred_fresh_prepared(&captured).unwrap(),
        (expected, true)
    );
    assert!(Arc::ptr_eq(
        &store.pending_payload(expected).unwrap().unwrap(),
        &original
    ));
    store.rotate_pending_for_rotation().unwrap();
    store.put_deferred_fresh_prepared(&captured).unwrap();
    assert_eq!(store.blocks_staged.load(Ordering::Relaxed), 1);
    store.restore_rotation_pending().unwrap();
    store.flush_pending().unwrap();
    store.set_cache_capacity_bytes(65536).unwrap();
    assert_eq!(store.get(expected).unwrap(), *original);
    // Fresh pages deliberately stage even if a verified durable copy exists.
    assert_eq!(
        store.put_deferred_fresh_prepared(&captured).unwrap(),
        (expected, true)
    );
    assert!(Arc::ptr_eq(
        &store.pending_payload(expected).unwrap().unwrap(),
        &original
    ));
    assert!(
        matches!(PreparedBlockSource::capture_shared(Arc::new(vec![0; MAX_BLOCK_BYTES + 1])),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput)
    );
}

#[test]
fn checkpoint_history_staging_retains_the_encoder_allocation() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let payload = vec![17; MAX_BLOCK_BYTES];
    let allocation = payload.as_ptr();
    let id = store.stage_checkpoint_history(payload).unwrap();
    let retained = store.pending_payload(id).unwrap().unwrap();
    assert_eq!(retained.as_ptr(), allocation);
    assert_eq!(retained.len(), MAX_BLOCK_BYTES);
    // Repeated content does not replace the first allocation or charge
    // another staged segment against the authority's residency budget.
    assert_eq!(
        store
            .stage_checkpoint_history(vec![17; MAX_BLOCK_BYTES])
            .unwrap(),
        id
    );
    assert_eq!(
        store.pending_payload(id).unwrap().unwrap().as_ptr(),
        allocation
    );
    assert_eq!(store.blocks_staged.load(Ordering::Relaxed), 1);
    assert_eq!(
        store
            .stage_checkpoint_history(vec![0; MAX_BLOCK_BYTES + 1])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn background_pack_wake_before_wait_preserves_the_notification() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let before = store.background_pack_revision();
    store.wake_background_packer().unwrap();
    assert!(store
        .wait_for_background_pack_change(before, Duration::ZERO)
        .unwrap());
    let unchanged = store.background_pack_revision();
    assert!(!store
        .wait_for_background_pack_change(unchanged, Duration::ZERO)
        .unwrap());
    store.stage_checkpoint_history(b"history".to_vec()).unwrap();
    assert!(store
        .wait_for_background_pack_change(unchanged, Duration::ZERO)
        .unwrap());
    let (id, _) = store
        .begin_background_pack(1, MAX_BLOCK_BYTES as u64)
        .unwrap()
        .unwrap();
    let reserved = store.background_pack_revision();
    store.fail_background_pack(id).unwrap();
    assert!(store
        .wait_for_background_pack_change(reserved, Duration::ZERO)
        .unwrap());
}

#[test]
fn checkpoint_wait_observes_completion_or_failure_before_sleep() {
    for completed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(BlockStore::initialize(directory.path()).unwrap());
        store.put_deferred(b"waiting payload").unwrap();
        let (segment_id, ids) = store.begin_background_pack(1, 1024).unwrap().unwrap();
        if completed {
            let segment = store
                .payload_segment_store()
                .unwrap()
                .create(segment_id, ids.clone(), |id| store.get(id))
                .unwrap();
            let reference = PayloadSegmentReference::new(
                segment.metadata(),
                segment.first_block_id(),
                segment.last_block_id(),
            )
            .unwrap();
            store.note_packed(&ids).unwrap();
            store
                .complete_background_pack(segment_id, reference)
                .unwrap();
        } else {
            store.fail_background_pack(segment_id).unwrap();
        }
        // Both states still own unpublished payloads. Neither has an active
        // create to wait for, even if the notification preceded this call.
        assert!(store.has_pending_payloads().unwrap());
        let waiting_store = Arc::clone(&store);
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiting_store.wait_for_background_pack(Duration::from_secs(30));
            sender.send(result).unwrap();
        });
        let result = receiver.recv_timeout(Duration::from_secs(2));
        // Release and join even on regression, before asserting the result.
        store.wake_background_packer().unwrap();
        waiter.join().unwrap();
        result
            .expect("finished reservation must not enter a timed wait")
            .unwrap();
    }
}

#[test]
fn background_pack_reservation_is_exclusive_and_recoverable() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let first = store.put_deferred(b"alpha").unwrap().0;
    let second = store.put_deferred(b"beta").unwrap().0;

    // Too small to reserve: the foreground keeps sub-threshold batches.
    assert!(store.begin_background_pack(1024, 2048).unwrap().is_none());

    let (segment_id, reserved) = store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .expect("staged batch is reservable");
    assert_eq!(
        reserved.iter().copied().collect::<BTreeSet<_>>(),
        [first, second].into_iter().collect::<BTreeSet<_>>()
    );
    // One pack at a time, and the reserved blocks leave the foreground
    // snapshot so no second segment duplicates them.
    assert!(store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .is_none());
    assert!(store.pending_checkpoint_snapshot().unwrap().0.is_empty());
    assert!(store.background_pack_creating().unwrap());

    // Failure releases the same payloads for the next attempt.
    store.fail_background_pack(segment_id).unwrap();
    assert!(!store.background_pack_creating().unwrap());
    let (segment_id, reserved) = store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .unwrap();
    assert_eq!(reserved.len(), 2);

    // Completion hands the batch to foreground publication exactly once.
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(segment_id, reserved.clone(), |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store.note_packed(&reserved).unwrap();
    store
        .complete_background_pack(segment_id, reference)
        .unwrap();
    assert!(store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .is_none());
    assert!(store.pending_checkpoint_snapshot().unwrap().0.is_empty());
    let (published_reference, packed, publication) = store
        .take_completed_background_pack()
        .unwrap()
        .expect("finished pack awaits publication");
    assert_eq!(published_reference.segment_id, segment_id);
    assert_eq!(packed, reserved.iter().copied().collect::<BTreeSet<_>>());
    assert!(store.take_completed_background_pack().unwrap().is_none());
    assert!(store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .is_none());
    assert_eq!(
        store.unpublished_background_segment_ids().unwrap(),
        vec![segment_id]
    );
    assert_eq!(
        store.pending_checkpoint_snapshot().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    // A failed publication releases admission but leaves every source
    // payload available for retry; no durable state was retired.
    drop(publication);
    assert!(store
        .unpublished_background_segment_ids()
        .unwrap()
        .is_empty());
    let (_, retry_ids) = store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .unwrap();
    assert_eq!(retry_ids, reserved);
}

#[test]
fn stolen_pack_completion_is_stale_not_a_hard_mismatch() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let first = store.put_deferred(&vec![3_u8; 1024]).unwrap().0;
    let second = store.put_deferred(&vec![4_u8; 1024]).unwrap().0;

    let (segment_id, reserved) = store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .unwrap();
    // The worker is mid-create when the checkpoint drain's wait budget
    // runs out: the drain steals the payloads and packs them in the
    // foreground.
    store.fail_active_background_pack().unwrap();
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(segment_id, reserved.clone(), |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    // The late completion is a quiet stale verdict, never the hard
    // mismatch that used to surface as a failed round.
    assert_eq!(
        store
            .complete_background_pack(segment_id, reference)
            .unwrap(),
        BackgroundPackCompletion::Stale
    );
    // Its redundant segment file is reclaimable and no payload is lost.
    assert!(
        store
            .payload_segment_store()
            .unwrap()
            .remove_segment(segment_id)
            .unwrap()
            > 0
    );
    assert_eq!(store.get(first).unwrap(), vec![3_u8; 1024]);
    assert_eq!(store.get(second).unwrap(), vec![4_u8; 1024]);
    // The reservation slot is free again immediately — no backoff state
    // survives to delay the next pack.
    let (_, retry_ids) = store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .unwrap();
    assert_eq!(retry_ids, reserved);
}

#[test]
fn unknown_pack_completion_remains_a_hard_mismatch() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    store.put_deferred(&vec![5_u8; 1024]).unwrap();
    let (_, reserved) = store
        .begin_background_pack(1, 1024 * 1024)
        .unwrap()
        .unwrap();
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), reserved.clone(), |id| store.get(id))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    // A completion that was never reserved and never stolen stays a
    // contract violation — the stale path must not swallow real bugs.
    let error = store
        .complete_background_pack(reference.segment_id, reference)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn background_pack_byte_cap_still_qualifies_below_minimum() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let first = store.put_deferred(&vec![1_u8; 5 * 1024 * 1024]).unwrap().0;
    let second = store.put_deferred(&vec![2_u8; 5 * 1024 * 1024]).unwrap().0;

    // 5 MiB + 5 MiB cannot both fit the 8 MiB budget: the batch stops
    // on the byte cap and qualifies without reaching the minimum.
    let (_, reserved) = store
        .begin_background_pack(8 * 1024 * 1024, 8 * 1024 * 1024)
        .unwrap()
        .expect("byte-capped batch is a full batch");
    assert_eq!(reserved.len(), 1);
    assert!(reserved.contains(&first) || reserved.contains(&second));
}

#[test]
fn background_pack_skips_oversized_lone_payloads() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let oversized = store.put_deferred(&vec![7_u8; 10 * 1024 * 1024]).unwrap().0;
    let small_a = store.put_deferred(&vec![8_u8; 1024 * 1024]).unwrap().0;
    let small_b = store.put_deferred(&vec![9_u8; 1024 * 1024]).unwrap().0;

    let (_, reserved) = store
        .begin_background_pack(1024 * 1024, 8 * 1024 * 1024)
        .unwrap()
        .expect("small payloads form a reservable batch");
    assert!(!reserved.is_empty());
    assert!(!reserved.contains(&oversized));
    let reserved_set: BTreeSet<_> = reserved.iter().copied().collect();
    assert!(reserved_set.is_subset(&[small_a, small_b].into_iter().collect()));
    // The oversized payload stays staged for the foreground loose path.
    assert!(store
        .pending_checkpoint_snapshot()
        .unwrap()
        .0
        .iter()
        .any(|(id, _)| *id == oversized));
}
#[test]
fn repeated_payload_reuses_one_verified_block() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let first = store.put(b"large tool result").unwrap();
    let second = store.put(b"large tool result").unwrap();
    assert_eq!(first, second);
    assert_eq!(store.get(first).unwrap(), b"large tool result");
}

#[test]
fn corrupted_block_fails_closed() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let id = store.put(b"durable").unwrap();
    let path = store.path(id);
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(HEADER_BYTES as u64)).unwrap();
    file.write_all(b"X").unwrap();
    file.sync_all().unwrap();
    assert_eq!(
        store.get(id).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

/// Only names an engine writer mints are collectable; every other `.new-*`
/// entry, near-miss spellings of a UUID included, fails closed.
#[test]
fn malformed_temporary_block_names_fail_closed() {
    let identifier = Uuid::from_bytes([0x3c; 16]);
    let hyphenated = identifier.hyphenated().to_string();
    for name in [
        ".new-not-a-uuid".to_owned(),
        format!(".new-{}", identifier.simple()),
        format!(".new-{}", hyphenated.to_uppercase()),
        format!(".new-{}", identifier.braced()),
        format!(".new-{hyphenated}.blk"),
        format!(".new-ren-{}", identifier.simple()),
        format!(".new-witness-{hyphenated}"),
    ] {
        let vfs = DeterministicVfs::new(None);
        let store = simulated_store(&vfs);
        let block_id = store.put(b"temporary-name-shard").unwrap();
        create_simulated_file(&vfs, &store.root.join(&block_id.to_hex()[..2]).join(&name));
        let error = store.plan_temporary_file().unwrap_err();
        assert_eq!(
            (error.kind(), error.to_string()),
            (
                io::ErrorKind::InvalidData,
                "temporary block filename is malformed".to_owned()
            ),
            "{name}"
        );
    }
}

/// Fails the first rename of `write` and then the writer's cleanup unlink,
/// leaving the exact staging file a crash between staging and rename
/// leaves. A no-fault run on an identically built store numbers the rename.
fn leave_writer_staging_file(
    open: impl Fn(&DeterministicVfs) -> BlockStore,
    write: impl Fn(&BlockStore) -> io::Result<()>,
) -> (DeterministicVfs, BlockStore) {
    let rename = {
        let vfs = DeterministicVfs::new(None);
        let store = open(&vfs);
        vfs.arm_fault(None).unwrap();
        write(&store).unwrap();
        let trace = vfs.trace().unwrap();
        trace
            .iter()
            .position(|operation| *operation == Operation::Rename)
            .unwrap()
            + 1
    };
    let vfs = DeterministicVfs::new(None);
    let store = open(&vfs);
    let failure = FaultAction::ErrorBefore(io::ErrorKind::Other);
    vfs.arm_faults(&[
        FaultRule {
            operation_number: rename as u64,
            action: failure,
        },
        FaultRule {
            operation_number: rename as u64 + 1,
            action: failure,
        },
    ])
    .unwrap();
    write(&store).unwrap_err();
    let trace = vfs.trace().unwrap();
    assert_eq!(trace.get(rename - 1), Some(&Operation::Rename));
    assert_eq!(
        trace.get(rename),
        Some(&Operation::RemoveFile),
        "the cleanup unlink must fail too"
    );
    vfs.arm_fault(None).unwrap();
    (vfs, store)
}

fn assert_staging_file_is_collected(store: &BlockStore, payload: &[u8], name_prefix: &str) {
    let shard = store
        .root
        .join(&BlockId::for_payload(payload).to_hex()[..2]);
    let candidate = store
        .plan_temporary_file()
        .unwrap()
        .candidate
        .expect("the writer's staging file is a collection candidate");
    assert_eq!(candidate.path.parent(), Some(shard.as_path()));
    let name = candidate.path.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with(name_prefix), "{name}");
    assert_eq!(
        store.remove_temporary_file(&candidate).unwrap(),
        candidate.file_bytes
    );
    assert!(store.plan_temporary_file().unwrap().candidate.is_none());
}

/// Both loose writers stage under a name the collectors accept, so a
/// staging file an interrupted write leaves never stops collection.
#[test]
fn staging_files_left_by_the_loose_writers_are_collected() {
    let payload = b"interrupted between staging and rename".to_vec();
    let (_vfs, store) =
        leave_writer_staging_file(simulated_store, |store| store.put_loose(&payload).map(drop));
    assert_staging_file_is_collected(&store, &payload, ".new-");

    let (_vfs, store) = leave_writer_staging_file(simulated_store, |store| {
        let (id, staged) = store.put_deferred_fresh(&payload)?;
        assert!(staged);
        store.flush_pending_subset(&BTreeSet::from([id]))
    });
    assert_staging_file_is_collected(&store, &payload, ".new-");
}

/// With v2 at-rest encryption, renaming `.new-<uuid>` -> `<id>.blk` does
/// zero re-encryption so an interrupted encrypted write leaves only the
/// loose writer's `.new-<uuid>` staging file; any legacy v1 `.new-ren-<uuid>`
/// staging file left beside a shard is also still collected.
#[test]
fn staging_files_left_by_the_at_rest_rename_are_collected() {
    let encrypted_store = |vfs: &DeterministicVfs| {
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let encrypting = crate::at_rest::EncryptingVfs::new(
            Arc::new(vfs.clone()),
            Path::new("/data"),
            crate::at_rest::AtRestKey::from_key([0x5e; 32]),
        );
        BlockStore::initialize_with_vfs(Path::new("/data"), Arc::new(encrypting)).unwrap()
    };
    let payload = b"interrupted inside the at-rest rename".to_vec();
    let (vfs, store) =
        leave_writer_staging_file(encrypted_store, |store| store.put_loose(&payload).map(drop));
    assert_staging_file_is_collected(&store, &payload, ".new-");

    // Legacy v1 `.new-ren-<hyphenated uuid>` staging files remain collectible.
    let shard = store
        .root
        .join(&BlockId::for_payload(&payload).to_hex()[..2]);
    let legacy_staging = shard.join(crate::vfs::hyphenated_temporary_name(
        ".new-ren-",
        Uuid::new_v4(),
    ));
    let mut legacy = vfs
        .open(
            &legacy_staging,
            OpenRequest {
                write: true,
                create_new: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    legacy.write_all_at(0, b"legacy-reencrypt-temp").unwrap();
    drop(legacy);
    assert_staging_file_is_collected(&store, &payload, ".new-ren-");
}

/// Payloads whose content-addressed blocks all land in `shard`.
fn payloads_in_shard(shard: u8, count: usize) -> Vec<Vec<u8>> {
    (0_u32..)
        .map(|value| format!("loose-listing-{shard:02x}-{value}").into_bytes())
        .filter(|payload| BlockId::for_payload(payload).0[0] == shard)
        .take(count)
        .collect()
}

fn create_simulated_file(vfs: &DeterministicVfs, path: &Path) {
    let mut file = vfs
        .open(
            path,
            OpenRequest {
                write: true,
                create_new: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    file.write_all_at(0, b"loose-listing-entry").unwrap();
}

/// The retired 20,000,000-entry store-wide listing total at test scale;
/// these fixtures list more entries than it, which used to fail closed.
const RETIRED_LISTING_TOTAL_AT_TEST_SCALE: usize = 16;

#[test]
fn block_listing_holds_one_shard_at_a_time_past_any_store_wide_total() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let mut expected = BTreeMap::<u8, Vec<BlockId>>::new();
    for shard in [0x00, 0x5a, 0xa5, 0xff] {
        for payload in payloads_in_shard(shard, 10) {
            expected
                .entry(shard)
                .or_default()
                .push(store.put_loose(&payload).unwrap());
        }
    }
    expected.values_mut().for_each(|ids| ids.sort_unstable());
    let mut visited = BTreeMap::new();
    store
        .visit_block_shards(|shard, block_ids| {
            assert!(visited.insert(shard, block_ids).is_none());
            Ok(())
        })
        .unwrap();
    // Each callback held its own shard's 10 IDs, never the store's 40.
    assert_eq!(visited, expected);
    assert!(visited.values().map(Vec::len).sum::<usize>() > RETIRED_LISTING_TOTAL_AT_TEST_SCALE);
}

#[test]
fn block_listing_takes_entry_kinds_from_the_directory_without_a_stat_per_file() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payloads = payloads_in_shard(0x3c, 12);
    let mut expected: Vec<_> = payloads
        .iter()
        .map(|payload| store.put_loose(payload).unwrap())
        .collect();
    expected.sort_unstable();
    create_simulated_file(&vfs, &store.root.join("3c").join(".new-in-progress"));
    vfs.arm_fault(None).unwrap();
    assert_eq!(store.list_block_ids(expected.len()).unwrap(), expected);
    let metadata_calls = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Metadata)
        .count();
    // Only the shard root's entry is classified by a metadata call; the
    // 12 block files and the skipped temporary are not.
    assert_eq!(metadata_calls, 1);
}

#[test]
fn block_listing_refuses_or_skips_odd_entries_exactly() {
    let shard = 0x6e;
    let payloads = payloads_in_shard(shard, 2);
    let named = BlockId::for_payload(&payloads[1]).to_hex();
    let foreign = BlockId::for_payload(&payloads_in_shard(shard ^ 1, 1)[0]).to_hex();
    let listing = |prepare: &dyn Fn(&DeterministicVfs, &Path)| {
        let vfs = DeterministicVfs::new(None);
        let store = simulated_store(&vfs);
        let listed = store.put_loose(&payloads[0]).unwrap();
        prepare(&vfs, &store.root.join(format!("{shard:02x}")));
        store
            .list_block_ids(1)
            .map(|ids| assert_eq!(ids, vec![listed]))
            .map_err(|error| (error.kind(), error.to_string()))
    };
    let refused = |message: &str| Err((io::ErrorKind::InvalidData, message.to_owned()));
    assert_eq!(
        listing(&|vfs, shard_path| create_simulated_file(vfs, &shard_path.join(".new-torn"))),
        Ok(())
    );
    assert_eq!(
        listing(&|vfs, shard_path| {
            create_simulated_file(vfs, &shard_path.join(format!("{named}.tmp")))
        }),
        refused("block filename suffix is invalid")
    );
    assert_eq!(
        listing(&|vfs, shard_path| {
            create_simulated_file(vfs, &shard_path.join(format!("{}.blk", &named[..63])))
        }),
        refused("block filename hash length mismatch")
    );
    assert_eq!(
        listing(&|vfs, shard_path| {
            create_simulated_file(vfs, &shard_path.join(format!("{foreign}.blk")))
        }),
        refused("block path does not match its identifier")
    );
    assert_eq!(
        listing(&|vfs, shard_path| {
            vfs.create_dir(&shard_path.join(format!("{named}.blk")))
                .unwrap()
        }),
        refused("block path does not match its identifier")
    );
}

#[cfg(unix)]
#[test]
fn block_listing_refuses_a_symbolic_link_named_like_a_block() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let payloads = payloads_in_shard(0x81, 2);
    let target = store.path(store.put(&payloads[0]).unwrap());
    let link = store.path(BlockId::for_payload(&payloads[1]));
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let error = store.list_block_ids(2).unwrap_err();
    assert_eq!(
        (error.kind(), error.to_string()),
        (
            io::ErrorKind::InvalidData,
            "VFS path may not be a symbolic link".to_owned()
        )
    );
}

#[test]
fn temporary_file_scan_reaches_a_candidate_past_any_store_wide_total() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    for payload in payloads_in_shard(0x00, 2 * RETIRED_LISTING_TOTAL_AT_TEST_SCALE) {
        store.put_loose(&payload).unwrap();
    }
    store.put_loose(&payloads_in_shard(0xff, 1)[0]).unwrap();
    let temporary = store
        .root
        .join("ff")
        .join(temporary_block_file_name(Uuid::from_bytes([0x3c; 16])));
    create_simulated_file(&vfs, &temporary);
    let plan = store.plan_temporary_file().unwrap();
    assert_eq!(
        plan.candidate.map(|candidate| candidate.path),
        Some(temporary)
    );
    // Shard 00's 32 entries, then the temporary, which sorts first in ff.
    assert_eq!(
        plan.scanned_entries,
        2 * RETIRED_LISTING_TOTAL_AT_TEST_SCALE as u64 + 1
    );
}

#[test]
fn staged_reference_flush_rejects_corrupt_duplicate_without_retiring_valid_payloads() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"complete carried source";
    let id = store.put_loose(payload).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    let mut file = vfs
        .open(
            &store.path(id),
            OpenRequest {
                write: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    file.write_all_at(HEADER_BYTES as u64, b"X").unwrap();
    file.sync_all().unwrap();
    assert_eq!(store.put_deferred_blob(payload).unwrap(), (id, true));
    assert_eq!(
        store
            .flush_pending_references(&BTreeSet::from([id]))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        store.pending_payload(id).unwrap().unwrap().as_slice(),
        payload
    );
    assert_eq!(
        store
            .read_loose_block(id, &store.path(id))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    // The caller must repair explicitly; failure did not silently rewrite.
    file.write_all_at(HEADER_BYTES as u64, &payload[..1])
        .unwrap();
    file.sync_all().unwrap();
    store.begin_relink_observation();
    store
        .flush_pending_references(&BTreeSet::from([id]))
        .unwrap();
    assert!(store.pending_payload(id).unwrap().is_none());
    assert!(store.any_relinked([id]).unwrap());
    drop(store);
    vfs.crash().unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs)).unwrap();
    assert_eq!(reopened.get(id).unwrap(), payload);
}

#[test]
fn staged_reference_flush_directory_and_sync_failures_keep_all_payloads() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let candidates: [&[u8]; 2] = [
        b"duplicate source survives sync failure",
        b"directory collision has no complete-copy witness",
    ];
    let (payload, directory_payload) =
        if BlockId::for_payload(candidates[0]) < BlockId::for_payload(candidates[1]) {
            (candidates[0], candidates[1])
        } else {
            (candidates[1], candidates[0])
        };
    let id = store.put_loose(payload).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    assert_eq!(store.put_deferred_blob(payload).unwrap(), (id, true));
    vfs.arm_operation_fault(
        Operation::SyncAll,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Other),
    )
    .unwrap();
    // The existing loose copy was synced before its rename at
    // publication, so the flush issues no per-file SyncAll for it: the
    // armed fault never fires, the flush succeeds, and the staged
    // duplicate retires against the verified durable copy.
    assert!(store
        .flush_pending_references(&BTreeSet::from([id]))
        .is_ok());
    assert!(!vfs.operation_fault_fired().unwrap());
    assert!(store.pending_payload(id).unwrap().is_none());
    assert_eq!(store.get(id).unwrap(), payload);
    assert_eq!(
        store.put_deferred_blob(payload).unwrap(),
        (id, true),
        "restage the duplicate for the directory-collision batch below"
    );
    vfs.arm_fault(None).unwrap();
    let directory_id = BlockId::for_payload(directory_payload);
    assert!(
        id < directory_id,
        "valid duplicate must be processed before the failing directory"
    );
    let shard = store.ensure_shard(directory_id).unwrap();
    vfs.create_dir(&store.path(directory_id)).unwrap();
    vfs.sync_directory(&shard).unwrap();
    assert_eq!(
        store.put_deferred_blob(directory_payload).unwrap(),
        (directory_id, true)
    );
    store.begin_relink_observation();
    assert_eq!(
        store
            .flush_pending_references(&BTreeSet::from([id, directory_id]))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(store.pending_payload(id).unwrap().is_some());
    assert!(store.pending_payload(directory_id).unwrap().is_some());
    assert!(
        store.any_relinked([id]).unwrap(),
        "first duplicate completed fresh verification before the batch failed"
    );
}

#[test]
fn rotation_staged_reference_flush_survives_power_loss() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"reference-only commit during rotation";
    let id = store.put_deferred(payload).unwrap().0;
    store.rotate_pending_for_rotation().unwrap();
    store
        .flush_pending_references(&BTreeSet::from([id]))
        .unwrap();
    drop(store);
    vfs.crash().unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs)).unwrap();
    assert_eq!(reopened.get(id).unwrap(), payload);
}

fn simulated_store(vfs: &DeterministicVfs) -> BlockStore {
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    BlockStore::initialize_with_vfs(Path::new("/data"), Arc::new(vfs.clone())).unwrap()
}

#[test]
fn repeated_reads_serve_from_payload_cache() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let id = store.put(b"cached payload").unwrap();
    let reads_after_put = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    assert_eq!(store.get(id).unwrap(), b"cached payload");
    assert_eq!(store.get(id).unwrap(), b"cached payload");
    assert_eq!(store.get(id).unwrap(), b"cached payload");
    let reads_after_gets = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    assert_eq!(reads_after_gets, reads_after_put + 1);
}

#[test]
fn cache_evicts_oldest_payloads_within_byte_budget() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    // Room for exactly one ten-byte payload and its entry overhead.
    store
        .set_cache_capacity_bytes(16 + BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES)
        .unwrap();
    let first = store.put(b"0123456789").unwrap();
    let second = store.put(b"abcdefghij").unwrap();
    assert_eq!(store.get(first).unwrap(), b"0123456789");
    assert_eq!(store.get(second).unwrap(), b"abcdefghij");
    let reads_before = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    // `first` was evicted when `second` landed; reading it again must go
    // back to disk, while `second` stays cached.
    assert_eq!(store.get(second).unwrap(), b"abcdefghij");
    assert_eq!(store.get(first).unwrap(), b"0123456789");
    let reads_after = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    assert_eq!(reads_after, reads_before + 1);
}

#[test]
fn traversal_reads_reuse_cached_payloads_without_admission_or_recency() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    // Room for exactly two ten-byte payloads and their entry overhead.
    store
        .set_cache_capacity_bytes(2 * (16 + BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES))
        .unwrap();
    let ids = [b"0123456789", b"abcdefghij", b"klmnopqrst", b"uvwxyz0123"]
        .map(|payload| store.put(payload).unwrap());
    let disk_reads = || {
        vfs.trace()
            .unwrap()
            .iter()
            .filter(|operation| **operation == Operation::Read)
            .count()
    };
    let cached = |id| store.cache.read().unwrap().peek_shared(id).is_some();
    assert_eq!(store.get(ids[0]).unwrap(), b"0123456789");
    assert_eq!(store.get(ids[1]).unwrap(), b"abcdefghij");
    let reads = disk_reads();
    // A cached copy serves the traversal without another disk read.
    assert_eq!(store.get_traversal(ids[0]).unwrap(), b"0123456789");
    assert_eq!(disk_reads(), reads);
    // Verified disk reads are returned but never admitted.
    assert_eq!(store.get_traversal(ids[2]).unwrap(), b"klmnopqrst");
    assert_eq!(store.get_traversal(ids[2]).unwrap(), b"klmnopqrst");
    assert_eq!(disk_reads(), reads + 2);
    assert!(cached(ids[0]) && cached(ids[1]) && !cached(ids[2]));
    // The traversal hit left `ids[0]` least recently used.
    assert_eq!(store.get(ids[3]).unwrap(), b"uvwxyz0123");
    assert!(!cached(ids[0]) && cached(ids[1]) && cached(ids[3]));
    let (staged, pending) = store.put_deferred(b"staged-only").unwrap();
    assert!(pending);
    let reads = disk_reads();
    assert_eq!(store.get_traversal(staged).unwrap(), b"staged-only");
    assert_eq!(disk_reads(), reads);
    assert!(!cached(staged));
}

#[test]
fn removed_blocks_leave_the_payload_cache() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize(directory.path()).unwrap();
    let id = store.put(b"reclaimable").unwrap();
    assert_eq!(store.get(id).unwrap(), b"reclaimable");
    store.remove_blocks(&[id]).unwrap();
    assert_eq!(store.get(id).unwrap_err().kind(), io::ErrorKind::NotFound);
}

#[test]
fn every_block_publish_operation_fails_to_absent_or_complete() -> io::Result<()> {
    let baseline_vfs = DeterministicVfs::new(None);
    let baseline_store = simulated_store(&baseline_vfs);
    baseline_vfs.arm_fault(None).unwrap();
    let id = baseline_store.put(b"referenced payload").unwrap();
    let trace = baseline_vfs.trace().unwrap();
    assert!(trace.contains(&Operation::Write));
    assert!(trace.contains(&Operation::SyncAll));
    assert!(trace.contains(&Operation::Rename));
    assert!(trace.contains(&Operation::SyncDirectory));

    for operation_number in 1..=trace.len() as u64 {
        let vfs = DeterministicVfs::new(None);
        let store = simulated_store(&vfs);
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = store.put(b"referenced payload");
        vfs.crash().unwrap();
        let recovered = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone()))?;
        match recovered.get(id) {
            Ok(payload) => assert_eq!(payload, b"referenced payload"),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
        }
    }

    for (index, operation) in trace.iter().enumerate() {
        let action = match operation {
            Operation::Write => Some(FaultAction::ShortWrite(7)),
            Operation::SyncAll | Operation::SyncDirectory => Some(FaultAction::DropSync),
            _ => None,
        };
        let Some(action) = action else {
            continue;
        };
        let vfs = DeterministicVfs::new(None);
        let store = simulated_store(&vfs);
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action,
        }))?;
        let _ = store.put(b"referenced payload");
        vfs.crash()?;
        let recovered = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone()))?;
        if matches!(action, FaultAction::DropSync) {
            assert_eq!(recovered.get(id)?, b"referenced payload");
        } else {
            assert_eq!(
                recovered.get(id).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    }
    Ok(())
}

/// A duplicate packed beyond the 16-candidate dedupe window is still
/// recognized as catalogued (never restaged), while full reads keep
/// resolving the deep original.
#[test]
fn deep_duplicate_restages_but_full_reads_stay_complete() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let shared = b"deep-duplicate-payload".to_vec();
    let shared_id = BlockId::for_payload(&shared);
    // Seventeen wide-range segments whose [first,last] windows all contain
    // the shared id; the shared block itself sits in the segment with the
    // lowest canonical key, beyond the window's hash-wise end.
    let mut straddlers: Vec<(BlockId, BlockId, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut nonce = 0_u32;
    while straddlers.len() < 17 {
        nonce += 1;
        let low_payload = format!("dedupe-window-low-{nonce}").into_bytes();
        let high_payload = format!("dedupe-window-high-{nonce}").into_bytes();
        let low = BlockId::for_payload(&low_payload);
        let high = BlockId::for_payload(&high_payload);
        if low < shared_id && shared_id < high {
            straddlers.push((low, high, low_payload, high_payload));
        }
    }
    let mut references = Vec::new();
    let mut packed_ids = vec![shared_id];
    // Give the original segment the smallest first_block_id of all
    // candidates, so it sorts beyond the 16-candidate hash-wise window.
    let mut floor_nonce = 0_u32;
    let floor_payload = loop {
        floor_nonce += 1;
        let candidate = format!("dedupe-window-floor-{floor_nonce}").into_bytes();
        let candidate_id = BlockId::for_payload(&candidate);
        if straddlers.iter().all(|(low, _, _, _)| candidate_id < *low) {
            break candidate;
        }
    };
    let floor_id = BlockId::for_payload(&floor_payload);
    packed_ids.push(floor_id);
    // The shared block exists only inside the packed segment — never as a
    // loose copy — so the windowed probe genuinely cannot reach it.
    let mut offline: std::collections::HashMap<BlockId, Vec<u8>> = std::collections::HashMap::new();
    offline.insert(floor_id, floor_payload);
    offline.insert(shared_id, shared.clone());
    let original_segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![floor_id, shared_id], |key| {
            offline
                .get(&key)
                .cloned()
                .ok_or_else(|| invalid_data("offline payload missing"))
        })
        .unwrap();
    references.push(
        PayloadSegmentReference::new(
            original_segment.metadata(),
            original_segment.first_block_id(),
            original_segment.last_block_id(),
        )
        .unwrap(),
    );
    for (low, high, low_payload, high_payload) in &straddlers {
        store.put(low_payload).unwrap();
        store.put(high_payload).unwrap();
        packed_ids.push(*low);
        packed_ids.push(*high);
        let segment = store
            .payload_segment_store()
            .unwrap()
            .create(Uuid::new_v4(), vec![*low, *high], |key| store.get(key))
            .unwrap();
        references.push(
            PayloadSegmentReference::new(
                segment.metadata(),
                segment.first_block_id(),
                segment.last_block_id(),
            )
            .unwrap(),
        );
    }
    store
        .install_payload_manifest(PayloadManifest::new(references).unwrap())
        .unwrap();
    store.note_packed(&packed_ids).unwrap();
    // The bounded probe window must not sweep, but it also must not
    // restage: the packed filter proves the deep duplicate is already
    // catalogued, so the put reports existing without a byte re-read.
    // Staged chunks stay disjoint from published segments (the invariant
    // the checkpoint pack merge relies on).
    assert_eq!(
        store
            .put_deferred_content(std::borrow::Cow::Borrowed(&shared), true)
            .unwrap(),
        (shared_id, false)
    );
    // Full reads keep complete coverage and resolve the deep original.
    assert_eq!(store.get(shared_id).unwrap(), shared);
    // Repeat probes answer the same way and never restage.
    assert_eq!(
        store
            .put_deferred_content(std::borrow::Cow::Borrowed(&shared), true)
            .unwrap(),
        (shared_id, false)
    );
}

#[test]
#[ignore = "Wave P3 release benchmark"]
fn bench_p3_concurrent_block_cache_and_segment_pack() {
    use std::time::Instant;
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let store = Arc::new(BlockStore::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap());
    let mut ids = Vec::with_capacity(256);
    for i in 0..256usize {
        let mut payload = vec![(i as u8).wrapping_mul(31); 4096];
        payload[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let id = store.put_loose(&payload).unwrap();
        let got = store.get_shared(id).unwrap();
        assert_eq!(got.len(), 4096);
        ids.push(id);
    }
    let ids = Arc::new(ids);
    const OPS_PER_THREAD: usize = 200_000;
    for threads in [1usize, 4, 8, 16] {
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let started = Instant::now();
        std::thread::scope(|s| {
            for t in 0..threads {
                let store = Arc::clone(&store);
                let ids = Arc::clone(&ids);
                let barrier = Arc::clone(&barrier);
                s.spawn(move || {
                    barrier.wait();
                    let mut sum = 0usize;
                    for i in 0..OPS_PER_THREAD {
                        let id = ids[(i + t * 17) & 255];
                        let buf = store.get_shared(id).unwrap();
                        sum = sum.wrapping_add(buf[0] as usize);
                    }
                    std::hint::black_box(sum);
                });
            }
        });
        let elapsed = started.elapsed().as_secs_f64();
        let total_ops = (threads * OPS_PER_THREAD) as f64;
        let mops = total_ops / elapsed / 1_000_000.0;
        println!(
            "P3_BENCH_BLOCK_CACHE_HIT threads={threads} ops={} ms={:.3} mops_s={mops:.3}",
            threads * OPS_PER_THREAD,
            elapsed * 1_000.0
        );
    }

    // Measure pack_payloads_into_segments (512 x 32 KiB = 16 MiB)
    let mut pack_payloads = Vec::with_capacity(512);
    for i in 0..512u32 {
        let mut raw = vec![0u8; 32 * 1024];
        blake3::Hasher::new()
            .update(b"p3-pack-bench")
            .update(&i.to_le_bytes())
            .finalize_xof()
            .fill(&mut raw);
        let id = BlockId::for_payload(&raw);
        pack_payloads.push((id, Arc::new(raw)));
    }
    crate::payload_segment::read_path_counters::take_index_work();
    let started = Instant::now();
    let batch = store
        .pack_payloads_into_segments(pack_payloads)
        .unwrap()
        .unwrap();
    let pack_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let (index_reads, index_bytes, _) =
        crate::payload_segment::read_path_counters::take_index_work();
    println!(
        "P3_BENCH_SEGMENT_PACK blocks=512 mib=16 pack_ms={pack_ms:.3} index_reads={index_reads} index_bytes={index_bytes}"
    );
    drop(batch);
}

#[test]
fn payload_routing_uses_compact_slots_shrinks_on_unroute_and_skips_redundant_rebuilds() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store.set_cache_capacity_bytes(0).unwrap();
    store
        .set_segment_index_cache_bytes(128 * 1024 * 1024)
        .unwrap();
    let (references, probes) = full_range_catalog(&store, 32, 256);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();

    let full_bytes = store.payload_routing_resident_bytes_for_test();
    let naive_104b_prefix_bytes = 32 * 256 * std::mem::size_of::<PayloadSegmentReference>();
    assert!(
        full_bytes > 0 && full_bytes < naive_104b_prefix_bytes / 2,
        "interned u16 slot routing ({full_bytes} B) must stay far smaller than storing full 104-byte segment references per prefix ({naive_104b_prefix_bytes} B)"
    );

    // Fluctuating host headroom that still fits existing routes must NEVER
    // trigger a full PayloadRouting::build copy when read_indexes == false.
    crate::payload_routing::route_counters::take_prefix_route_writes();
    store
        .set_segment_index_cache_bytes(120 * 1024 * 1024)
        .unwrap();
    store
        .set_segment_index_cache_bytes(126 * 1024 * 1024)
        .unwrap();
    assert_eq!(
        crate::payload_routing::route_counters::take_prefix_route_writes(),
        0,
        "budget refreshes that keep all routed segments within budget must not rebuild PayloadRouting"
    );

    // Dropping 30 of 32 segments must shrink routing allocations and keep the
    // remaining 2 segments resolvable.
    store
        .install_payload_manifest(PayloadManifest::new(references[..2].to_vec()).unwrap())
        .unwrap();
    let shrunk_bytes = store.payload_routing_resident_bytes_for_test();
    assert!(
        shrunk_bytes < full_bytes / 2,
        "dropping 30 of 32 segments must reclaim routing memory (before={full_bytes}, after={shrunk_bytes})"
    );
    assert!(store.get(probes[0]).is_ok());
    assert!(store.get(probes[1]).is_ok());
}

#[test]
fn cold_reopen_read_hints_skip_catalog_scans_and_history_lookup_after_compaction() {
    const SEGMENTS: usize = 32;
    const BLOCKS: usize = 64;
    // routing_budget = budget / 8; hint capacity = routing_budget / 16 / 192 = 16.
    // A single 64-block segment verification therefore flushes older FIFO hints.
    const HINT_CAPACITY: usize = 16;
    const SEGMENT_CACHE_BUDGET: usize = HINT_CAPACITY * 192 * 16 * 8;

    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store
        .set_segment_index_cache_bytes(SEGMENT_CACHE_BUDGET)
        .unwrap();
    let (mut references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();

    // Build the published CatalogLocationTable (steady-state serving).
    drop(store.traversal_reader(|| Ok(())).unwrap());

    // Flush read_hints via a newly verified 64-block segment (> HINT_CAPACITY).
    store
        .verify_payload_segment(&references[SEGMENTS - 1])
        .unwrap();

    // Read page_a (oldest segment, decoded into DecodedPageCache and evicted from
    // raw BlockPayloadCache) and page_b (stays in BlockPayloadCache) while the
    // CatalogLocationTable is live.
    let page_a = probes[0];
    let page_b = probes[1];
    let page_c = probes[2];
    let bytes_a = store.get_shared(page_a).unwrap();
    store.evict_cached_block(page_a);
    let bytes_b = store.get(page_b).unwrap();
    let bytes_c = store.get(page_c).unwrap();
    // Drop page_c from the raw block cache and seed its pre-compaction hint so
    // only segment-drop hint remapping can track its move to `replacement`.
    store.cache.write().unwrap().remove(page_c);
    store
        .read_hints
        .write()
        .unwrap()
        .remember(page_c, references[2].segment_id);

    // Compact/rewrite references[2] into a replacement segment without calling
    // verify_payload_segment and without deriving a new CatalogLocationTable.
    let incoming_payload = b"compaction-incoming-block".to_vec();
    let incoming_id = BlockId::for_payload(&incoming_payload);
    let mut replacement_ids = vec![page_c, incoming_id];
    replacement_ids.sort_unstable();
    let replacement_segment = store
        .payload_segment_store()
        .unwrap()
        .create(catalog_segment_id(SEGMENTS + 10), replacement_ids, |id| {
            if id == page_c {
                Ok(bytes_c.clone())
            } else {
                Ok(incoming_payload.clone())
            }
        })
        .unwrap();
    let replacement_ref = PayloadSegmentReference::new(
        replacement_segment.metadata(),
        replacement_segment.first_block_id(),
        replacement_segment.last_block_id(),
    )
    .unwrap();
    let old_seg_2 = references[2].segment_id;
    references[2] = replacement_ref;
    let updated_manifest = PayloadManifest::new(references).unwrap();
    store
        .install_payload_manifest(updated_manifest.clone())
        .unwrap();
    store
        .payload_segment_store()
        .unwrap()
        .defer_segment_retirement(old_seg_2)
        .unwrap();

    // Also install a loose block and a history routing catalog spanning the full
    // ID range so cold HistoryRead::Point probes expose any unnecessary history
    // routing lookup.
    let loose_payload = b"cold-loose-entity-page".to_vec();
    let loose_id = store.put_loose(&loose_payload).unwrap();
    let source_bytes = vec![0x5a_u8; 256];
    let source_id = store.put_loose(&source_bytes).unwrap();
    let mut history_entries = BTreeMap::new();
    for bound in [BlockId([0x00; 32]), BlockId([0xff; 32])] {
        history_entries.insert(
            bound,
            crate::history_payload::PayloadLocation {
                source: source_id,
                source_bytes: source_bytes.len() as u32,
                offset: 0,
                length: 1,
            },
        );
    }
    let sources = BTreeSet::from([source_id]);
    let routing_root = crate::history_payload::RoutingRoot::default()
        .append(&store, &history_entries, &sources)
        .unwrap();
    let routing_root_bytes = routing_root.encode().unwrap();
    let routing_root_id = store.put_loose(&routing_root_bytes).unwrap();
    let history_manifest = crate::history::HistoryManifest {
        checkpoint_sequence: 1,
        checkpoint_hash: [0; 32],
        payload_index_root_id: Some(routing_root_id),
        manifest_page_ids: Vec::new(),
        segments: vec![crate::history::HistorySegmentReference {
            block_id: source_id,
            payload_index_block_id: Some(BlockId([0x77; 32])),
            first_sequence: 1,
            last_sequence: 1,
            parent_hash: [0; 32],
            terminal_hash: [0; 32],
        }],
        page_cache: Default::default(),
    };
    store.cache.write().unwrap().remove(loose_id);
    store.cache.write().unwrap().remove(source_id);
    store.cache.write().unwrap().remove(routing_root_id);

    store.save_read_hints().unwrap();
    drop(store);

    // Cold reopen: no CatalogLocationTable, unbuilt packed_filter, empty open_cache.
    let reopened = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone())).unwrap();
    reopened
        .set_segment_index_cache_bytes(SEGMENT_CACHE_BUDGET)
        .unwrap();
    reopened
        .install_recovery_payload_manifest(updated_manifest)
        .unwrap();
    let decoded_root = crate::history_payload::RoutingRoot::decode(
        &reopened.get_materialized_shared(routing_root_id).unwrap(),
    )
    .unwrap();
    reopened
        .install_history_payload_catalog(&history_manifest, Some(decoded_root))
        .unwrap();
    assert!(reopened.published_catalog_locations_for_test().is_none());
    assert!(!reopened.packed_filter_state_for_test().0);

    crate::payload_segment::read_path_counters::take();
    crate::payload_segment::read_path_counters::take_index_work();
    take_history_lookup_calls_for_test();
    vfs.arm_fault(None).unwrap();

    assert_eq!(reopened.get(page_a).unwrap(), *bytes_a);
    assert_eq!(reopened.get(page_b).unwrap(), bytes_b);
    assert_eq!(reopened.get(page_c).unwrap(), bytes_c);
    assert_eq!(reopened.get(loose_id).unwrap(), loose_payload);

    let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
    let (index_reads, index_bytes, _) =
        crate::payload_segment::read_path_counters::take_index_work();
    let history_lookups = take_history_lookup_calls_for_test();
    let opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|op| **op == Operation::Open)
        .count();
    println!(
        "cold_reopen_read_hints history_lookups={history_lookups} witness_checks={witness_checks} \
         index_reads={index_reads} index_bytes={index_bytes} opens={opens}"
    );
    assert_eq!(
        history_lookups, 0,
        "hinted and loose point reads on cold open must not probe history routing"
    );
    assert_eq!(
        witness_checks, 3,
        "each hinted packed page must probe only its owning segment"
    );
    assert_eq!(
        index_reads, 3,
        "each hinted packed page must verify only its owning segment index"
    );
    assert!(
        opens <= 7,
        "expected at most 2 opens per distinct hinted segment plus 1 loose open, got {opens}"
    );
}

#[test]
fn read_hints_merge_remaps_without_evicting_and_boot_priority_survives_narrow_load() {
    const SEGMENTS: usize = 12;
    const BLOCKS: usize = 32;
    const HINT_CAPACITY: usize = 8;
    const BUDGET: usize = HINT_CAPACITY * 192 * 16 * 8;
    const NARROW_BUDGET: usize = 2 * 192 * 16 * 8;

    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    store.set_cache_capacity_bytes(0).unwrap();
    store.set_segment_index_cache_bytes(BUDGET).unwrap();
    let (mut references, probes) = full_range_catalog(&store, SEGMENTS, BLOCKS);
    store
        .install_payload_manifest(PayloadManifest::new(references.clone()).unwrap())
        .unwrap();

    // Exact-union merge of references[0] (32 blocks > HINT_CAPACITY) plus 1 new
    // block must remap probes[0] in place without evicting unrelated probes[1].
    store
        .read_hints
        .write()
        .unwrap()
        .remember(probes[1], references[1].segment_id);
    store
        .read_hints
        .write()
        .unwrap()
        .remember(probes[0], references[0].segment_id);
    let seg_store = store.payload_segment_store().unwrap();
    let base_ref = references[0];
    let base_segment = seg_store.open_segment(base_ref.segment_id).unwrap();
    let added_payload = b"merge-added-single-block".to_vec();
    let added_id = BlockId::for_payload(&added_payload);
    let mut merged_ids: Vec<BlockId> = base_segment.block_ids().collect();
    merged_ids.push(added_id);
    merged_ids.sort_unstable();
    let (merged_ref, merged_segment) = seg_store
        .create_verified(catalog_segment_id(SEGMENTS + 1), merged_ids, |id| {
            if id == added_id {
                Ok(added_payload.clone())
            } else {
                Ok(base_segment.get(id).unwrap().unwrap())
            }
        })
        .unwrap();
    store
        .install_verified_merged_payload_segment(
            &merged_ref,
            merged_segment,
            &base_ref,
            &base_segment,
            &[added_id],
        )
        .unwrap();
    references[0] = merged_ref;
    let merged_manifest = PayloadManifest::new(references.clone()).unwrap();
    store
        .install_payload_manifest(merged_manifest.clone())
        .unwrap();
    assert_eq!(
        store
            .read_hints
            .read()
            .unwrap()
            .candidate(probes[0], &merged_manifest),
        Some(merged_ref),
        "merged base hint must remap to the replacement segment"
    );
    assert_eq!(
        store
            .read_hints
            .read()
            .unwrap()
            .candidate(probes[1], &merged_manifest),
        Some(references[1]),
        "exact-union merge must not flush unrelated hints via base block churn"
    );

    // Build CatalogLocationTable, then install a replacement for references[2]
    // with cache empty and verify empty-cache hint remapping updates probes[2]
    // while leaving probes[1] untouched.
    store
        .read_hints
        .write()
        .unwrap()
        .remember(probes[2], references[2].segment_id);
    let bytes_2 = store.get(probes[2]).unwrap();
    let extra_payload = b"empty-cache-remap-extra".to_vec();
    let extra_id = BlockId::for_payload(&extra_payload);
    let mut rep_ids = vec![probes[2], extra_id];
    rep_ids.sort_unstable();
    let rep_seg = seg_store
        .create(catalog_segment_id(SEGMENTS + 2), rep_ids, |id| {
            if id == probes[2] {
                Ok(bytes_2.clone())
            } else {
                Ok(extra_payload.clone())
            }
        })
        .unwrap();
    let rep_ref = PayloadSegmentReference::new(
        rep_seg.metadata(),
        rep_seg.first_block_id(),
        rep_seg.last_block_id(),
    )
    .unwrap();
    references[2] = rep_ref;
    let manifest_after_rep = PayloadManifest::new(references.clone()).unwrap();
    store
        .install_payload_manifest(manifest_after_rep.clone())
        .unwrap();
    assert_eq!(
        store
            .read_hints
            .read()
            .unwrap()
            .candidate(probes[2], &manifest_after_rep),
        Some(rep_ref)
    );

    // Publish CatalogLocationTable, flush hints with unrelated entries, then seed
    // probes[5] and probes[6] as boot-priority blocks and inject a stale hint for
    // probes[7] plus a deleted-block hint for a nonexistent block.
    drop(store.traversal_reader(|| Ok(())).unwrap());
    let deleted_id = BlockId::for_payload(b"never-in-any-segment-deleted");
    {
        let mut hints = store.read_hints.write().unwrap();
        hints.remember(probes[7], Uuid::new_v4());
        hints.remember(deleted_id, Uuid::new_v4());
        for (idx, id) in probes.iter().enumerate().take(5) {
            hints.remember(*id, references[idx].segment_id);
        }
    }
    store.note_boot_priority_blocks(&[probes[5], probes[6]]);
    store.save_read_hints().unwrap();
    // Stale hint for probes[7] re-resolved; deleted hint dropped.
    assert_eq!(
        store
            .read_hints
            .read()
            .unwrap()
            .candidate(probes[7], &manifest_after_rep),
        Some(references[7])
    );
    assert!(store
        .read_hints
        .read()
        .unwrap()
        .snapshot_ordered()
        .iter()
        .all(|(id, _)| *id != deleted_id));
    drop(store);

    // Narrow-budget cold load (capacity = 2) keeps the 2 boot-priority blocks at
    // the trailing end of payload-read-hints.cache.
    let narrow =
        crate::payload_hints::PayloadHints::load(Path::new("/data"), &vfs, NARROW_BUDGET / 8);
    assert_eq!(
        narrow.snapshot_ordered(),
        vec![
            (probes[5], references[5].segment_id),
            (probes[6], references[6].segment_id),
        ]
    );

    // Also verify a corrupted loose duplicate falls through cleanly on cold
    // HistoryRead::Point without returning corrupted bytes.
    let reopened = BlockStore::open_with_vfs(Path::new("/data"), Arc::new(vfs.clone())).unwrap();
    reopened.set_segment_index_cache_bytes(BUDGET).unwrap();
    reopened
        .install_recovery_payload_manifest(manifest_after_rep)
        .unwrap();
    let expected_9 = reopened.get(probes[9]).unwrap();
    reopened.cache.write().unwrap().clear();
    reopened
        .read_hints
        .write()
        .unwrap()
        .replace_ordered(Vec::new());
    let loose_path = reopened.path(probes[9]);
    let _ = reopened.put_loose(&expected_9).unwrap();
    reopened.cache.write().unwrap().clear();
    {
        let mut file = vfs
            .open(
                &loose_path,
                OpenRequest {
                    read: true,
                    write: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let mut corrupt = vec![0u8; 4];
        file.read_exact_at(16, &mut corrupt).unwrap();
        corrupt[0] ^= 0xff;
        file.write_all_at(16, &corrupt).unwrap();
    }
    let source_bytes = vec![0x33_u8; 128];
    let source_id = reopened.put_loose(&source_bytes).unwrap();
    let mut history_entries = BTreeMap::new();
    for bound in [BlockId([0x00; 32]), BlockId([0xff; 32])] {
        history_entries.insert(
            bound,
            crate::history_payload::PayloadLocation {
                source: source_id,
                source_bytes: source_bytes.len() as u32,
                offset: 0,
                length: 1,
            },
        );
    }
    let routing_root = crate::history_payload::RoutingRoot::default()
        .append(&reopened, &history_entries, &BTreeSet::from([source_id]))
        .unwrap();
    let routing_root_id = reopened.put_loose(&routing_root.encode().unwrap()).unwrap();
    let history_manifest = crate::history::HistoryManifest {
        checkpoint_sequence: 1,
        checkpoint_hash: [0; 32],
        payload_index_root_id: Some(routing_root_id),
        manifest_page_ids: Vec::new(),
        segments: vec![crate::history::HistorySegmentReference {
            block_id: source_id,
            payload_index_block_id: Some(BlockId([0x78; 32])),
            first_sequence: 1,
            last_sequence: 1,
            parent_hash: [0; 32],
            terminal_hash: [0; 32],
        }],
        page_cache: Default::default(),
    };
    reopened
        .install_history_payload_catalog(&history_manifest, Some(routing_root))
        .unwrap();
    assert_eq!(reopened.get(probes[9]).unwrap(), expected_9);
}
