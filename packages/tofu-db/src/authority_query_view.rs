//! Published query facade over entity roots; keeps read-only authority persona
//! construction and live configuration in one boundary. Commands/preparation
//! retain writer certification and the original snapshot path; a command only
//! rehearses its reads here, on a replica whose transactions are dropped.
use super::*;
use std::sync::RwLock;
#[derive(Clone)]
pub(super) struct ReadOptions {
    event_read_epoch: Uuid,
    sync_lineage_epoch: u64,
    worker_lease_clock: Arc<crate::worker_lease_clock::WorkerLeaseClock>,
    worker_control: Arc<crate::worker_control::WorkerControl>,
    foreground_admissions: Arc<std::sync::atomic::AtomicU64>,
    authority_admission: Arc<crate::authority_admission::AuthorityAdmission>,
    canonical_json_cache: Arc<crate::canonical_json_bytes::cache::CanonicalProofCache>,
    decoded_chunk_cache: Arc<crate::blob::decode_cache::DecodedChunkCache>,
    logical_outbox: Option<LogicalOutboxRuntime>,
    timer_live_capacity: usize,
    resident_projections: Arc<crate::turn::projection_residency::ResidentProjections>,
    system_task_holds: Arc<crate::scheduler::SystemTaskHolds>,
    projection_checkpoint_bytes: Arc<std::sync::atomic::AtomicU64>,
    blob_encoder: Option<Arc<crate::blob::ChunkEncoder>>,
}
impl ReadOptions {
    fn capture(database: &AuthorityDatabase) -> Self {
        Self {
            blob_encoder: database
                .entities
                .writer_engine()
                .ok()
                .map(|engine| engine.shared_blob_encoder()),
            event_read_epoch: database.event_read_epoch,
            sync_lineage_epoch: database.sync_lineage_epoch,
            worker_lease_clock: Arc::clone(&database.worker_lease_clock),
            worker_control: Arc::clone(&database.worker_control),
            foreground_admissions: Arc::clone(&database.foreground_admissions),
            authority_admission: Arc::clone(&database.authority_admission),
            canonical_json_cache: Arc::clone(&database.canonical_json_cache),
            decoded_chunk_cache: Arc::clone(&database.decoded_chunk_cache),
            logical_outbox: database.logical_outbox.clone(),
            timer_live_capacity: database.timer_live_capacity,
            resident_projections: Arc::clone(&database.resident_projections),
            system_task_holds: Arc::clone(&database.system_task_holds),
            projection_checkpoint_bytes: Arc::clone(&database.projection_checkpoint_bytes),
        }
    }
    fn build(&self, entities: EntityDatabase) -> AuthorityDatabase {
        AuthorityDatabase {
            entities,
            event_read_epoch: self.event_read_epoch,
            sync_lineage_epoch: self.sync_lineage_epoch,
            worker_lease_clock: Arc::clone(&self.worker_lease_clock),
            worker_control: Arc::clone(&self.worker_control),
            foreground_admissions: Arc::clone(&self.foreground_admissions),
            authority_admission: Arc::clone(&self.authority_admission),
            canonical_json_cache: Arc::clone(&self.canonical_json_cache),
            decoded_chunk_cache: Arc::clone(&self.decoded_chunk_cache),
            logical_outbox: self.logical_outbox.clone(),
            timer_live_capacity: self.timer_live_capacity,
            preparation: None,
            online_gc: std::sync::Mutex::new(None),
            backup_anchors: std::sync::Mutex::new(Vec::new()),
            search_invalidations: Default::default(),
            // Queries only peek the writer's committed live projections;
            // command paths alone take or publish them.
            resident_projections: Arc::clone(&self.resident_projections),
            system_task_holds: Arc::clone(&self.system_task_holds),
            projection_checkpoint_bytes: Arc::clone(&self.projection_checkpoint_bytes),
            published_query_options: None,
            published_query_results: None,
        }
    }
}
#[derive(Clone)]
pub(crate) struct PublishedQueryView {
    entities: Arc<crate::entity::PublishedEntityReads>,
    options: Arc<RwLock<ReadOptions>>,
    results: Arc<crate::query_result_cache::QueryResultCache>,
}
pub(crate) struct CachedQueryResult {
    response: Arc<crate::transaction_ir::IrResponse>,
}
impl CachedQueryResult {
    pub(crate) fn from_response(response: Arc<crate::transaction_ir::IrResponse>) -> Self {
        Self { response }
    }
    pub(crate) fn into_response(self) -> crate::transaction_ir::IrResponse {
        (*self.response).clone()
    }
    #[cfg(test)]
    pub(crate) fn payload_bytes(&self) -> &[u8] {
        &self.response
    }
}
// Published replicas and answers never advance the authority's foreground
// progress: they take no authority mutex, so they cannot prove that a holder
// released it, and counting them would hide a wedged holder from the watch.
impl PublishedQueryView {
    pub(crate) fn try_cached(
        &self,
        key: crate::query_result_cache::Lookup<'_>,
    ) -> Option<CachedQueryResult> {
        // Empty, uncacheable and evicted keys avoid health/publication locks.
        // The owned candidate is never an answer until live generation proof.
        let (stored, response) = self.results.candidate(key)?;
        // Contended or poisoned configuration refuses the candidate.
        let _options = self.options.try_read().ok()?;
        if !self
            .entities
            .with_healthy_current_snapshot(|snapshot| snapshot == stored)?
        {
            return None;
        }
        Some(CachedQueryResult { response })
    }
    pub(crate) fn is_healthy_current_snapshot(
        &self,
        expected: crate::entity::EntitySnapshot,
    ) -> bool {
        self.options.try_read().is_ok()
            && self
                .entities
                .with_healthy_current_snapshot(|snapshot| snapshot == expected)
                .unwrap_or(false)
    }
    pub(crate) fn query_cache_capacity(&self) -> usize {
        self.results.capacity()
    }
    pub(crate) fn remember(
        &self,
        request: &crate::protocol::Request,
        snapshot: crate::entity::EntitySnapshot,
        response: &crate::server::response::DispatchedResponse,
    ) {
        if request.command_id.is_some() {
            return;
        }
        let Some(admission) = response.cache_admission() else {
            return;
        };
        self.entities.with_healthy_current_snapshot(|current| {
            if current == snapshot {
                self.results.insert(
                    request.into(),
                    snapshot,
                    response.payload.len(),
                    admission,
                    || response.snapshot_cache_copy(),
                );
            }
        });
    }
    pub(crate) fn try_build(&self) -> Option<io::Result<AuthorityDatabase>> {
        // Configuration is copied under its read guard. A failed/contended
        // optional mirror uses the original authority path, never stale data.
        let options = self.options.try_read().ok()?;
        let result = self.entities.try_build()?;
        Some(result.map(|entities| options.build(entities)))
    }
    /// Runs `f` against a strictly non-blocking, zero-pin, cache-only replica
    /// of the current acknowledged snapshot without holding `options` or
    /// `entities.state` read locks across `f`. Returns `None` on any
    /// contention, health uncertainty, or if `f` declines (e.g. cold page miss).
    pub(crate) fn try_with_cache_only<T>(
        &self,
        f: impl FnOnce(crate::entity::EntitySnapshot, AuthorityDatabase) -> Option<T>,
    ) -> Option<T> {
        let options = self.options.try_read().ok()?.clone();
        self.entities
            .with_healthy_cache_only(|snapshot, entities| f(snapshot, options.build(entities)))
    }
    /// The newest publication, acknowledged or not, for commit rehearsals
    /// that answer no reader (`PublishedEntityReads::try_build_latest`).
    pub(crate) fn try_build_latest(&self) -> Option<io::Result<AuthorityDatabase>> {
        let options = self.options.try_read().ok()?;
        let result = self.entities.try_build_latest()?;
        Some(result.map(|entities| options.build(entities)))
    }
    /// `try_build_latest` with private blob staging, for a command that
    /// rehearses its reads before it queues for the writer. Never committed.
    pub(crate) fn try_build_rehearsal(&self) -> Option<io::Result<AuthorityDatabase>> {
        let options = self.options.try_read().ok()?;
        let encoder = options.blob_encoder.clone()?;
        let result = self.entities.try_build_latest()?;
        Some(result.and_then(|entities| options.build(entities).into_rehearsal_replica(encoder)))
    }
    /// Lock-free preparation replica over the newest published snapshot for
    /// parallel-safe commands (`turn.event.record`, etc.), eliminating the
    /// first global authority mutex acquisition per parallel command. Falls
    /// back to `None` whenever options are contended, read-only, or the
    /// published view is unhealthy/unavailable.
    pub(crate) fn try_build_preparation(&self) -> Option<io::Result<AuthorityDatabase>> {
        let options = self.options.try_read().ok()?;
        let encoder = options.blob_encoder.clone()?;
        let result = self.entities.try_build_latest()?;
        Some(result.and_then(|entities| options.build(entities).into_preparation_replica(encoder)))
    }
    pub(crate) fn observer(&self) -> PublishedQueryObserver {
        PublishedQueryObserver {
            entities: Arc::clone(&self.entities),
            options: Arc::clone(&self.options),
            metadata_bytes: self.metadata_bytes(),
            results: Arc::clone(&self.results),
        }
    }
    pub(crate) fn metadata_bytes(&self) -> usize {
        self.entities.metadata_bytes()
            + std::mem::size_of::<RwLock<ReadOptions>>()
            + 2 * std::mem::size_of::<usize>()
    }
}
impl AuthorityDatabase {
    pub(crate) fn enable_published_queries(&mut self) -> io::Result<PublishedQueryView> {
        let entities = self.entities.enable_published_queries()?;
        let options = match &self.published_query_options {
            Some(options) => Arc::clone(options),
            None => {
                let options = Arc::new(RwLock::new(ReadOptions::capture(self)));
                self.published_query_options = Some(Arc::clone(&options));
                options
            }
        };
        let results = self
            .published_query_results
            .get_or_insert_with(|| {
                Arc::new(crate::query_result_cache::QueryResultCache::new(
                    self.canonical_json_cache
                        .observer()
                        .metrics()
                        .capacity_bytes,
                ))
            })
            .clone();
        Ok(PublishedQueryView {
            entities,
            options,
            results,
        })
    }
    pub(super) fn refresh_published_query_options(&self) {
        if let Some(options) = &self.published_query_options {
            *options.write().unwrap_or_else(|error| error.into_inner()) =
                ReadOptions::capture(self);
        }
    }
}

#[derive(Clone)]
pub struct PublishedQueryObserver {
    entities: Arc<crate::entity::PublishedEntityReads>,
    options: Arc<RwLock<ReadOptions>>,
    results: Arc<crate::query_result_cache::QueryResultCache>,
    metadata_bytes: usize,
}
impl PublishedQueryObserver {
    pub fn metrics(&self) -> serde_json::Value {
        let mut value = self.entities.metrics();
        value["available"] =
            (value["available"].as_bool().unwrap_or(false) && !self.options.is_poisoned()).into();
        value["metadataBytes"] = self.metadata_bytes.into();
        value["queryResults"] = self.results.metrics();
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn published_query_worker_clock_shares_live_epoch_and_utc_rollback() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = AuthorityDatabase::initialize(directory.path()).unwrap();
        writer.set_worker_lease_test_time(100_000);
        let view = writer.enable_published_queries().unwrap();
        let replica = view.try_build().unwrap().unwrap();
        assert_eq!(replica.worker_lease_epoch(), writer.worker_lease_epoch());
        writer.set_worker_lease_test_time(180_000);
        writer.set_worker_queue_test_time(90_000);
        let sample = replica.worker_clock_snapshot().unwrap();
        assert_eq!(sample.lease_now_ms, 180_000);
        assert_eq!(sample.utc_now_ms, 90_000);
        writer.set_worker_lease_test_time(190_000);
        assert_eq!(replica.worker_lease_now_ms().unwrap(), 190_000);
    }
    #[test]
    fn published_query_configuration_tracks_authority_overrides_and_poison_falls_back() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = AuthorityDatabase::initialize(directory.path()).unwrap();
        let view = writer.enable_published_queries().unwrap();
        writer.configure_timer_live_capacity(8).unwrap();
        writer
            .configure_logical_outbox(&[9; 32], 65536, 4096)
            .unwrap();
        let replica = view.try_build().unwrap().unwrap();
        assert_eq!(replica.timer_live_capacity, 0);
        assert_eq!(
            replica.logical_outbox.as_ref().unwrap().cipher.key_id(),
            writer.logical_outbox.as_ref().unwrap().cipher.key_id()
        );
        drop(replica);
        let _ = std::panic::catch_unwind(|| {
            let _guard = view.options.write().unwrap();
            panic!("optional query configuration poison");
        });
        assert!(view.try_build().is_none());
        assert_eq!(writer.build_read_replica().unwrap().timer_live_capacity, 0);
    }

    #[test]
    fn published_query_replicas_observe_the_advancing_authority_lease_clock() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = AuthorityDatabase::initialize(directory.path()).unwrap();
        writer.set_worker_lease_test_time(100_000);
        let view = writer.enable_published_queries().unwrap();
        let first = view.try_build().unwrap().unwrap();
        assert_eq!(first.worker_lease_now_ms().unwrap(), 100_000);
        writer.set_worker_lease_test_time(110_000);
        writer.set_worker_queue_test_time(90_000);
        let second = view.try_build().unwrap().unwrap();
        for replica in [&first, &second] {
            let sample = replica.worker_clock_snapshot().unwrap();
            assert_eq!(sample.lease_now_ms, 110_000);
            assert_eq!(sample.utc_now_ms, 90_000);
            assert_eq!(replica.worker_lease_epoch(), writer.worker_lease_epoch());
        }
    }
}

#[cfg(test)]
#[path = "authority_query_cache_tests.rs"]
mod authority_query_cache_tests;
