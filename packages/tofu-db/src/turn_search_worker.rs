//! Bounded authority-to-search projection maintenance round.
//! Source rows are read from a batch-scoped pinned read replica, never
//! under the foreground authority mutex. Activation/backfill commits and the
//! exact-token acknowledge use the writer (2026-09-22 FUSE: one cold source page had
//! serialized swarm writers for ~0.5 s).
//!
//! A dirty conversation costs what changed (R5-SP): its live Turns' projection
//! revisions (index rows only) and retained archive IDs are diffed against the
//! scope's item records, and only new, changed, removed or interrupted items
//! are read and written. A settled Turn is indexed once; pending and running
//! Turns cost a metadata read and write nothing. A changed dirty epoch
//! survives exact-token ACK and schedules another diff.

use std::io;
use std::sync::{Arc, Mutex, TryLockError};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::compaction_archive::search_source::SearchSourceArchive;
use crate::generated_conversation_search::SOURCE_PAGE_ROWS;
use crate::search_dirty::{self, DirtyConversation};
use crate::turn::{self, SearchSourceTurn};
use crate::turn_search_projection::{
    ScopeItem, ScopeItemContent, ScopeItemKey, TurnSearchDocument, TurnSearchProjection,
};

const MAX_SOURCE_PAGES: usize = crate::generated_tofudb_ir::SEARCH_PROJECTION_MAXIMUM_SOURCE_PAGES;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TurnSearchWorkerMetrics {
    pub dirty_conversations: u64,
    pub rebuilt_conversations: u64,
    pub removed_conversations: u64,
    pub acknowledged_tokens: u64,
    pub source_pages: u64,
    pub indexed_turns: u64,
    pub skipped_oversized_turns: u64,
    pub source_bytes: u64,
    pub foreground_deferrals: u64,
    pub page_budget_exhaustions: u64,
    /// Recorded items retracted because their source changed or vanished.
    pub retracted_items: u64,
    /// Logical (owner-budget) bytes of the projection rows those retractions
    /// deleted; physical reclamation is reported by the projection's store.
    pub retracted_logical_bytes: u64,
    /// Conversations whose source the projection refused with a permanent
    /// (InvalidInput) error: logged once with their identity and
    /// acknowledged, so the rest of the batch proceeds and no round retries
    /// them until their source changes again.
    pub permanent_failures: u64,
}

fn poisoned(name: &str) -> io::Error {
    io::Error::other(format!("{name} mutex is poisoned"))
}

fn try_authority<'a>(
    authority: &'a Arc<Mutex<AuthorityDatabase>>,
    metrics: &mut TurnSearchWorkerMetrics,
) -> io::Result<Option<crate::authority_admission::NotifyingAuthorityGuard<'a>>> {
    match crate::authority_admission::try_lock_authority_notifying(authority) {
        Ok(database) => Ok(Some(database)),
        Err(TryLockError::WouldBlock) => {
            metrics.foreground_deferrals = metrics.foreground_deferrals.saturating_add(1);
            Ok(None)
        }
        Err(TryLockError::Poisoned(_)) => Err(poisoned("turn-search authority")),
    }
}

fn projection_lock(
    projection: &Arc<Mutex<TurnSearchProjection>>,
) -> io::Result<std::sync::MutexGuard<'_, TurnSearchProjection>> {
    projection
        .lock()
        .map_err(|_| poisoned("turn-search projection"))
}

#[cfg(test)]
fn acknowledge(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    scope: crate::maintenance::MaintenanceScope,
    dirty: &DirtyConversation,
    metrics: &mut TurnSearchWorkerMetrics,
) -> io::Result<bool> {
    let Some(mut database) = try_authority(authority, metrics)? else {
        return Ok(false);
    };
    let _hold = crate::authority_watch::AuthorityHoldTimer::probe("search.acknowledge");
    let acknowledged =
        database.acknowledge_search_dirty(scope.tenant_id, scope.owner_user_id, &dirty.tokens)?;
    metrics.acknowledged_tokens = metrics
        .acknowledged_tokens
        .saturating_add(acknowledged as u64);
    Ok(true)
}

fn acknowledge_batch(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    scope: crate::maintenance::MaintenanceScope,
    tokens: &[crate::search_dirty::DirtyToken],
    metrics: &mut TurnSearchWorkerMetrics,
) -> io::Result<bool> {
    if tokens.is_empty() {
        return Ok(true);
    }
    let Some(mut database) = try_authority(authority, metrics)? else {
        return Ok(false);
    };
    let _hold = crate::authority_watch::AuthorityHoldTimer::probe("search.acknowledge");
    let acknowledged =
        database.acknowledge_search_dirty_batch(scope.tenant_id, scope.owner_user_id, tokens)?;
    metrics.acknowledged_tokens = metrics
        .acknowledged_tokens
        .saturating_add(acknowledged as u64);
    Ok(true)
}

/// Switches the projection store to deferred WAL sync (`Normal`) for one
/// batch of dirty conversations, then restores `Strict` (issuing one covering
/// `fdatasync`) before any authority dirty token is acknowledged. Dropping
/// early on an error or cancellation restores `Strict` without acknowledging.
struct ProjectionBatchDurabilityGuard<'a> {
    projection: &'a Arc<Mutex<TurnSearchProjection>>,
    active: bool,
}

impl<'a> ProjectionBatchDurabilityGuard<'a> {
    fn enter(projection: &'a Arc<Mutex<TurnSearchProjection>>) -> io::Result<Self> {
        projection_lock(projection)?.set_wal_durability(crate::wal::WalDurability::Normal)?;
        Ok(Self {
            projection,
            active: true,
        })
    }

    fn commit_strict(mut self) -> io::Result<()> {
        self.active = false;
        projection_lock(self.projection)?.set_wal_durability(crate::wal::WalDurability::Strict)
    }
}

impl Drop for ProjectionBatchDurabilityGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut guard) = projection_lock(self.projection) {
                let _ = guard.set_wal_durability(crate::wal::WalDurability::Strict);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConversationIndexOutcome {
    Completed,
    PageBudgetExhausted,
    Stopped,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn process_conversation(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    dirty: &DirtyConversation,
    source: AuthorityTransaction,
    metrics: &mut TurnSearchWorkerMetrics,
    replica: &AuthorityDatabase,
    should_stop: &impl Fn() -> bool,
) -> io::Result<bool> {
    match process_conversation_index(
        projection,
        scope,
        dirty,
        source,
        metrics,
        replica,
        should_stop,
    )? {
        ConversationIndexOutcome::Completed => acknowledge(authority, scope, dirty, metrics),
        ConversationIndexOutcome::PageBudgetExhausted => Ok(true),
        ConversationIndexOutcome::Stopped => Ok(false),
    }
}

#[allow(clippy::too_many_arguments)]
fn process_conversation_index(
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    dirty: &DirtyConversation,
    mut source: AuthorityTransaction,
    metrics: &mut TurnSearchWorkerMetrics,
    replica: &AuthorityDatabase,
    should_stop: &impl Fn() -> bool,
) -> io::Result<ConversationIndexOutcome> {
    if should_stop() {
        return Ok(ConversationIndexOutcome::Stopped);
    }
    // Source reads run on the pinned read replica: they never hold the
    // foreground authority mutex, so a slow-mount page read can never
    // serialize a foreground writer behind it (2026-09-22 FUSE bench:
    // one cold 8-row source page ≈ the observed ~0.5 s swarm write p99).
    // Anything the replica snapshot misses stays dirty through the
    // exact-token acknowledge below and is diffed again by a later round.
    let conversation = dirty.conversation_id.as_str();
    let header =
        crate::conversation_header::search_projection_header(replica, &mut source, conversation)?;
    let Some((updated_at_ms, title)) = header else {
        projection_lock(projection)?.remove_conversation(
            scope.tenant_id,
            scope.owner_user_id,
            conversation,
        )?;
        metrics.removed_conversations = metrics.removed_conversations.saturating_add(1);
        return Ok(ConversationIndexOutcome::Completed);
    };
    let incremental_diff =
        match crate::search_dirty::read_incremental_hints(replica, &mut source, conversation)? {
            Some(dirty_turns) => projection_lock(projection)?.try_incremental_diff_scope(
                scope.tenant_id,
                scope.owner_user_id,
                conversation,
                &title,
                &dirty_turns,
            )?,
            None => None,
        };
    let diff = match incremental_diff {
        Some(diff) => diff,
        None => {
            let turns = turn::search_projection_revisions(replica, &mut source, conversation)?;
            let archives = crate::compaction_archive::search_source::archive_ids(
                replica,
                &mut source,
                conversation,
            )?;
            projection_lock(projection)?.diff_scope(
                scope.tenant_id,
                scope.owner_user_id,
                conversation,
                &turns,
                &archives,
            )?
        }
    };
    // Only stop between complete storage operations: a retraction, an index
    // page and the publish each commit whole, and the diff of a later round
    // resumes from the item records; dirty tokens stay until the final ACK.
    if should_stop() {
        return Ok(ConversationIndexOutcome::Stopped);
    }
    let retracted = projection_lock(projection)?.retract_scope_items(
        scope.tenant_id,
        scope.owner_user_id,
        conversation,
        &diff.retract,
        &title,
        diff.rebuild,
    )?;
    metrics.retracted_items = metrics
        .retracted_items
        .saturating_add(diff.retract.len() as u64);
    metrics.retracted_logical_bytes = metrics.retracted_logical_bytes.saturating_add(retracted);
    let mut pages = ScopePages {
        projection,
        scope,
        conversation,
        title: &title,
        pending: Vec::new(),
        pending_documents: 0,
        flushed: 0,
    };
    for (turn_id, revision) in &diff.turns {
        if should_stop() {
            return Ok(stopped(metrics, &pages));
        }
        let key = ScopeItemKey::turn(turn_id);
        match turn::search_projection_turn(replica, &mut source, conversation, turn_id)? {
            SearchSourceTurn::Transient => continue,
            SearchSourceTurn::Hidden => pages.push(key, *revision, PendingContent::Hidden)?,
            SearchSourceTurn::Oversized => {
                metrics.skipped_oversized_turns = metrics.skipped_oversized_turns.saturating_add(1);
                pages.push(key, *revision, PendingContent::Oversized)?;
            }
            SearchSourceTurn::Documents {
                documents,
                source_bytes,
            } => {
                metrics.indexed_turns = metrics.indexed_turns.saturating_add(1);
                metrics.source_bytes = metrics.source_bytes.saturating_add(source_bytes);
                pages.push_documents(key, *revision, documents)?;
            }
        }
        if pages.flushed >= MAX_SOURCE_PAGES {
            return Ok(page_budget_exhausted(metrics, pages.flushed));
        }
    }
    for archive in &diff.archives {
        if should_stop() {
            return Ok(stopped(metrics, &pages));
        }
        let key = ScopeItemKey::archive(archive);
        match crate::compaction_archive::search_source::archive_documents(
            replica,
            &mut source,
            archive,
        )? {
            SearchSourceArchive::Oversized => {
                metrics.skipped_oversized_turns = metrics.skipped_oversized_turns.saturating_add(1);
                pages.push(key, 0, PendingContent::Oversized)?;
            }
            SearchSourceArchive::Documents {
                documents,
                source_bytes,
                ..
            } => {
                let mut messages = documents
                    .iter()
                    .map(|document| document.ordinal)
                    .collect::<Vec<_>>();
                messages.dedup();
                metrics.indexed_turns = metrics.indexed_turns.saturating_add(messages.len() as u64);
                metrics.source_bytes = metrics.source_bytes.saturating_add(source_bytes);
                pages.push_documents(key, 0, documents)?;
            }
        }
        if pages.flushed >= MAX_SOURCE_PAGES {
            return Ok(page_budget_exhausted(metrics, pages.flushed));
        }
    }
    pages.flush()?;
    if should_stop() {
        return Ok(stopped(metrics, &pages));
    }
    metrics.source_pages = metrics.source_pages.saturating_add(pages.flushed as u64);
    let first_publish = projection_lock(projection)?.publish_scope(
        scope.tenant_id,
        scope.owner_user_id,
        conversation,
        updated_at_ms,
        &title,
    )?;
    // A scope whose content changed; a header re-key alone is not counted.
    if first_publish || diff.rebuild || pages.flushed != 0 || !diff.retract.is_empty() {
        metrics.rebuilt_conversations = metrics.rebuilt_conversations.saturating_add(1);
    }
    Ok(ConversationIndexOutcome::Completed)
}

fn stopped(
    metrics: &mut TurnSearchWorkerMetrics,
    pages: &ScopePages<'_>,
) -> ConversationIndexOutcome {
    metrics.source_pages = metrics.source_pages.saturating_add(pages.flushed as u64);
    ConversationIndexOutcome::Stopped
}

/// A conversation whose changed items need more than one round's page budget
/// keeps its dirty tokens: later rounds resume from its item records, and the
/// owner's coverage reports indexing until the scope matches its source.
fn page_budget_exhausted(
    metrics: &mut TurnSearchWorkerMetrics,
    pages: usize,
) -> ConversationIndexOutcome {
    metrics.source_pages = metrics.source_pages.saturating_add(pages as u64);
    metrics.page_budget_exhaustions = metrics.page_budget_exhaustions.saturating_add(1);
    ConversationIndexOutcome::PageBudgetExhausted
}

enum PendingContent {
    Hidden,
    Oversized,
    Documents {
        documents: Vec<TurnSearchDocument>,
        last: bool,
    },
}

struct PendingItem {
    key: ScopeItemKey,
    revision: u64,
    content: PendingContent,
}

/// Items read for one scope, written in transactions of at most
/// SOURCE_PAGE_ROWS documents (the projection's write bound); an item with
/// more documents spans consecutive pages.
struct ScopePages<'a> {
    projection: &'a Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    conversation: &'a str,
    title: &'a str,
    pending: Vec<PendingItem>,
    pending_documents: usize,
    flushed: usize,
}

impl ScopePages<'_> {
    fn push(
        &mut self,
        key: ScopeItemKey,
        revision: u64,
        content: PendingContent,
    ) -> io::Result<()> {
        self.pending.push(PendingItem {
            key,
            revision,
            content,
        });
        Ok(())
    }

    /// Queue an item's documents, writing every page they fill. A page is
    /// one complete storage operation, so stops are checked between items.
    fn push_documents(
        &mut self,
        key: ScopeItemKey,
        revision: u64,
        mut documents: Vec<TurnSearchDocument>,
    ) -> io::Result<()> {
        loop {
            let room = SOURCE_PAGE_ROWS - self.pending_documents;
            let rest = documents.split_off(room.min(documents.len()));
            self.pending_documents += documents.len();
            let last = rest.is_empty();
            self.pending.push(PendingItem {
                key: key.clone(),
                revision,
                content: PendingContent::Documents { documents, last },
            });
            if self.pending_documents == SOURCE_PAGE_ROWS {
                self.flush()?;
            }
            if last {
                return Ok(());
            }
            documents = rest;
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let items: Vec<ScopeItem<'_>> = self
            .pending
            .iter()
            .map(|item| ScopeItem {
                key: &item.key,
                revision: item.revision,
                content: match &item.content {
                    PendingContent::Hidden => ScopeItemContent::Hidden,
                    PendingContent::Oversized => ScopeItemContent::Oversized,
                    PendingContent::Documents { documents, last } => ScopeItemContent::Documents {
                        documents,
                        last: *last,
                    },
                },
            })
            .collect();
        projection_lock(self.projection)?.index_scope_items(
            self.scope.tenant_id,
            self.scope.owner_user_id,
            self.conversation,
            self.title,
            &items,
        )?;
        self.pending.clear();
        self.pending_documents = 0;
        self.flushed += 1;
        Ok(())
    }
}

/// Internal/operator entry point: schedule exactly this explicit owner scope.
/// This does not claim legacy global RPC semantics or projection completion.
pub fn schedule_owner_search_backfill(
    database: &mut AuthorityDatabase,
    scope: crate::maintenance::MaintenanceScope,
) -> io::Result<u64> {
    let mut transaction = database.begin(scope.tenant_id, scope.owner_user_id)?;
    let state = crate::semantic_executor::search_backfill::schedule(database, &mut transaction)?;
    database.commit(transaction)?;
    Ok(state.generation)
}

/// One explicit batch, never deferred for foreground pressure. Deferral needs
/// the maintenance worker's long-lived sampler: a sampler created per call only
/// spans this batch's own commits and unrelated process-wide activity.
pub fn process_turn_search_batch(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
) -> io::Result<TurnSearchWorkerMetrics> {
    process_turn_search_batch_with_admission(authority, projection, scope, || false)
}

pub(crate) fn process_turn_search_batch_with_admission_and_stop(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    defer: impl FnMut() -> bool,
    should_stop: impl Fn() -> bool,
) -> io::Result<TurnSearchWorkerMetrics> {
    process_turn_search_batch_with_control(
        authority,
        projection,
        scope,
        defer,
        wait_for_authority_durability,
        should_stop,
    )
}

fn wait_for_authority_durability(
    witness: Option<(crate::wal::WalBarrier, crate::wal::WalWitness)>,
) -> io::Result<()> {
    if let Some((barrier, witness)) = witness {
        // Share the single WAL barrier liveness contract with foreground
        // commits instead of a shorter private deadline: a slow but live
        // fsync must let this batch finish rather than fail and rebuild it.
        barrier.wait_witness(
            &witness,
            std::time::Instant::now() + crate::wal::MAX_BARRIER_WAIT,
        )?;
    }
    Ok(())
}

fn process_turn_search_batch_with_admission(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    defer: impl FnMut() -> bool,
) -> io::Result<TurnSearchWorkerMetrics> {
    process_turn_search_batch_with_durability(
        authority,
        projection,
        scope,
        defer,
        wait_for_authority_durability,
    )
}

fn process_turn_search_batch_with_durability(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    defer: impl FnMut() -> bool,
    wait: impl FnOnce(Option<(crate::wal::WalBarrier, crate::wal::WalWitness)>) -> io::Result<()>,
) -> io::Result<TurnSearchWorkerMetrics> {
    process_turn_search_batch_with_control(authority, projection, scope, defer, wait, || false)
}

fn process_turn_search_batch_with_control(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    projection: &Arc<Mutex<TurnSearchProjection>>,
    scope: crate::maintenance::MaintenanceScope,
    mut defer: impl FnMut() -> bool,
    wait: impl FnOnce(Option<(crate::wal::WalBarrier, crate::wal::WalWitness)>) -> io::Result<()>,
    should_stop: impl Fn() -> bool,
) -> io::Result<TurnSearchWorkerMetrics> {
    let mut metrics = TurnSearchWorkerMetrics::default();
    if should_stop() {
        return Ok(metrics);
    }
    TurnSearchProjection::open_in_background(projection)?;
    let invalidations = projection_lock(projection)?.search_invalidations();
    let Some(database) = try_authority(authority, &mut metrics)? else {
        return Ok(metrics);
    };
    let capture_hold =
        crate::authority_watch::AuthorityHoldTimer::probe("search.activation-capture");
    // Fail closed before touching either store if deferred WAL durability has
    // no healthy coordinator. Capture a fresh covering witness after commits.
    database.wal_durability_witness()?;
    // Later commits are counted; earlier ones remain durable tokens that the
    // listing below, which always follows this hold, observes.
    if let Some(invalidations) = &invalidations {
        database.attach_search_invalidations(invalidations);
    }
    let source_uuid = database.authority_uuid();
    let mut activation_read = database.begin(scope.tenant_id, scope.owner_user_id)?;
    let authority_activation = crate::semantic_executor::search_backfill::load_activation(
        &database,
        &mut activation_read,
    )?;
    drop(activation_read);
    drop(capture_hold);
    drop(database);
    // The target has its own durable store. Never hold the foreground writer
    // across its read/commit I/O. Keep the existing source-key read boundary;
    // reacquisition validates its identity/version before any source mutation.
    let (activation, needs_acknowledgement) = projection_lock(projection)?.prepare_owner(
        scope.tenant_id,
        scope.owner_user_id,
        source_uuid,
        authority_activation,
    )?;
    if should_stop() {
        return Ok(metrics);
    }
    let Some(mut database) = try_authority(authority, &mut metrics)? else {
        return Ok(metrics);
    };
    let search_hold = crate::authority_watch::AuthorityHoldTimer::probe("search.prepare");
    let activation_hold = crate::authority_watch::AuthorityHoldTimer::probe("search.activation");
    database.wal_durability_witness()?;
    if database.authority_uuid() != source_uuid {
        metrics.foreground_deferrals += 1;
        return Ok(metrics);
    }
    let mut activation_read = database.begin(scope.tenant_id, scope.owner_user_id)?;
    let current_activation = crate::semantic_executor::search_backfill::load_activation(
        &database,
        &mut activation_read,
    )?;
    drop(activation_read);
    if current_activation != authority_activation {
        // A pending target remains invisible and retryable. It must never
        // overwrite or acknowledge a newer source activation/authority.
        metrics.foreground_deferrals += 1;
        return Ok(metrics);
    }
    if needs_acknowledgement {
        let mut transaction = database.begin(scope.tenant_id, scope.owner_user_id)?;
        if crate::semantic_executor::search_backfill::activate(
            &database,
            &mut transaction,
            activation,
        )? {
            database.commit(transaction)?;
        }
    }
    drop(activation_hold);
    // Enqueue the next backfill page before selecting dirty work. Otherwise a
    // fresh projection first drains every existing token and then invalidates
    // the same corpus again. While backfill is pending, leave tokens beyond
    // its cursor queued so each source header is scheduled before rebuilding.
    let checkpoint = {
        let _hold = crate::authority_watch::AuthorityHoldTimer::probe("search.backfill");
        crate::semantic_executor::search_backfill::consume_page(
            &mut database,
            scope.tenant_id,
            scope.owner_user_id,
        )?
        .checkpoint
    };
    let mut dirty = {
        let _hold = crate::authority_watch::AuthorityHoldTimer::probe("search.dirty-list");
        search_dirty::list(&database, scope.tenant_id, scope.owner_user_id)?
    };
    // Counted commits are serialized with the listing by this same hold.
    let observed = invalidations
        .as_ref()
        .and_then(|invalidations| invalidations.committed(scope.tenant_id, scope.owner_user_id));
    // consume_page returned the exact read/committed state. The writer hold
    // is uninterrupted and dirty-list is read-only, so another checkpoint
    // transaction adds no validation; the WAL publication fence stays below.
    let indexed = dirty.is_empty() && checkpoint.as_ref().is_some_and(|state| state.complete);
    let backfill_generation = checkpoint.as_ref().map(|state| state.generation);
    if let Some(checkpoint) = checkpoint.filter(|state| !state.complete) {
        dirty.retain(|item| item.conversation_id.as_bytes() <= checkpoint.cursor.as_slice());
    }
    metrics.dirty_conversations = dirty.len() as u64;
    // Build one pinned read replica for the whole batch while still holding
    // the authority: the build is a microsecond Arc/pin registration with no
    // mount I/O, and every per-conversation source read then runs off-mutex
    // (docs/STORAGE_TOFUDB.md §Snapshot read lane). A fenced authority or a
    // saturated pin registry defers the batch; the dirty tokens persist and
    // the next round retries.
    let deferred = !dirty.is_empty() && defer();
    let replica = if dirty.is_empty() || deferred {
        None
    } else {
        match database.build_read_replica() {
            Ok(replica) => Some(replica),
            Err(_) => {
                drop(search_hold);
                drop(database);
                return Ok(metrics);
            }
        }
    };
    let sources = match &replica {
        Some(replica) => dirty
            .iter()
            .map(|_| replica.begin(scope.tenant_id, scope.owner_user_id))
            .collect::<io::Result<Vec<_>>>()?,
        None => Vec::new(),
    };
    // This prefix covers activation + checkpoint + page invalidations and all
    // source rows in the pinned replica. Both Strict group-commit and Normal
    // mode can return from authority.commit before this prefix is durable.
    let witness = database.wal_durability_witness()?;
    drop(search_hold);
    drop(database);
    wait(witness)?;
    // No authority/projection mutex spans the wait. On failure the pending
    // marker stays fenced, and durable checkpoint/dirty state permits retry.
    if let Some(generation) = backfill_generation {
        projection_lock(projection)?.observe_backfill_generation(
            scope.tenant_id,
            scope.owner_user_id,
            generation,
        )?;
    }
    if needs_acknowledgement {
        projection_lock(projection)?.acknowledge_owner_backfill(
            scope.tenant_id,
            scope.owner_user_id,
            source_uuid,
            activation,
        )?;
    }
    projection_lock(projection)?.set_owner_indexing(
        scope.tenant_id,
        scope.owner_user_id,
        !indexed,
    )?;
    if indexed {
        projection_lock(projection)?.mark_gram_index_ready(scope.tenant_id, scope.owner_user_id)?;
        if let (Some(invalidations), Some(observed)) = (&invalidations, observed) {
            invalidations.mark_consumed(scope.tenant_id, scope.owner_user_id, observed);
        }
    }
    // Publish truthful coverage even when pressure defers the rebuild itself.
    // Report pending debt so maintenance does not mistake deferral for idleness.
    if deferred {
        metrics.foreground_deferrals = 1;
        return Ok(metrics);
    }
    let Some(replica) = replica else {
        return Ok(metrics);
    };
    let durability_guard = ProjectionBatchDurabilityGuard::enter(projection)?;
    let mut pending_ack_tokens = Vec::new();
    let mut stopped_mid_batch = false;
    for (dirty, source) in dirty.iter().zip(sources) {
        let outcome = match process_conversation_index(
            projection,
            scope,
            dirty,
            source,
            &mut metrics,
            &replica,
            &should_stop,
        ) {
            // InvalidInput is the engine's refusal of the request itself (a
            // value or identity past a bound): the same source fails the same
            // way on every round. Retrying it suspended the whole owner's
            // search maintenance behind one conversation, so it is recorded
            // once and its dirty work acknowledged; a later change to the
            // conversation schedules it again. Every page committed before the
            // refusal stays an incomplete item record that the next diff
            // retracts.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                metrics.permanent_failures = metrics.permanent_failures.saturating_add(1);
                crate::engine_log::warn(
                    "search_permanent_failure",
                    &format!(
                        "tenant={} owner={} conversation={} error={error}; acknowledged without indexing",
                        scope.tenant_id, scope.owner_user_id, dirty.conversation_id
                    ),
                );
                ConversationIndexOutcome::Completed
            }
            result => result?,
        };
        match outcome {
            ConversationIndexOutcome::Completed => {
                pending_ack_tokens.extend(dirty.tokens.iter().cloned());
            }
            ConversationIndexOutcome::PageBudgetExhausted => {}
            ConversationIndexOutcome::Stopped => {
                stopped_mid_batch = true;
                break;
            }
        }
    }
    // Flush every projection write from this batch with a single Strict
    // fdatasync BEFORE acknowledging any dirty token on the source authority.
    durability_guard.commit_strict()?;
    if !stopped_mid_batch && !pending_ack_tokens.is_empty() {
        let _ = acknowledge_batch(authority, scope, &pending_ack_tokens, &mut metrics)?;
    }
    Ok(metrics)
}

#[cfg(test)]
#[path = "turn_search_worker_activation_tests.rs"]
mod activation_tests;

#[cfg(test)]
#[path = "turn_search_worker_footprint_tests.rs"]
mod footprint_tests;

#[cfg(test)]
#[path = "turn_search_worker_item_record_tests.rs"]
mod item_record_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_header::{CreateRequest, DeleteRequest, TurnDefaults};
    use crate::turn::AppendSettledRequest;
    use crate::turn_search_projection::ConversationSearchRequest;

    #[test]
    fn shutdown_stops_between_source_pages_without_ack_and_retry_finishes() {
        use std::cell::Cell;
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut transaction,
            &CreateRequest {
                conversation_id: "conversation".into(),
                title: "shutdownneedle".into(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 100,
                updated_at_ms: 100,
                committed_at_ms: 100,
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
        append_turn(
            &mut database,
            "one",
            "assistant",
            "main",
            "completed",
            serde_json::json!({"content": "shutdownneedle"}),
            101,
        );
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let checkpoints = Cell::new(0);
        // First source page is complete, but the archive source still needs
        // its probe. Stop there, before publish or exact-token ACK.
        let interrupted = process_turn_search_batch_with_control(
            &authority,
            &projection,
            scope,
            || false,
            wait_for_authority_durability,
            || {
                let n = checkpoints.get() + 1;
                checkpoints.set(n);
                n >= 6
            },
        )
        .unwrap();
        assert_eq!(interrupted.source_pages, 1);
        assert_eq!(interrupted.rebuilt_conversations, 0);
        assert_eq!(interrupted.acknowledged_tokens, 0);
        assert!(search(&projection, "shutdownneedle").is_empty());
        {
            let database = authority.lock().unwrap();
            assert!(!search_dirty::list(&database, 7, 11).unwrap().is_empty());
        }
        // A process replacement must also recover the unpublished staging
        // state and exact dirty tokens, not just an in-memory retry.
        drop(authority);
        drop(projection);
        let authority = Arc::new(Mutex::new(
            AuthorityDatabase::open(source_dir.path()).unwrap(),
        ));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::open(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let finished =
            process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                .unwrap();
        assert_eq!(finished.rebuilt_conversations, 1);
        assert!(finished.acknowledged_tokens > 0);
        assert_eq!(search(&projection, "shutdownneedle").len(), 1);
        // No new work is admitted once stop is already set.
        let stopped = process_turn_search_batch_with_control(
            &authority,
            &projection,
            scope,
            || false,
            wait_for_authority_durability,
            || true,
        )
        .unwrap();
        assert_eq!(stopped, TurnSearchWorkerMetrics::default());
    }

    #[test]
    fn activation_ack_waits_off_mutex_for_durable_authority_and_survives_rotation() {
        use crate::semantic_executor::search_backfill;
        use crate::vfs::{DeterministicVfs, Vfs};
        use crate::wal::{WalBarrier, WalDurability};
        use std::path::Path;

        for mode in [WalDurability::Strict, WalDurability::Normal] {
            let vfs = Arc::new(DeterministicVfs::new(None));
            vfs.create_dir(Path::new("/source")).unwrap();
            vfs.sync_directory(Path::new("/")).unwrap();
            let mut database =
                AuthorityDatabase::initialize_with_vfs(Path::new("/source"), vfs.clone()).unwrap();
            let source = database.authority_uuid();
            database.set_wal_durability(mode).unwrap();
            // No driver: every asynchronous commit remains unsynced until the
            // explicit worker publication barrier below. No timing assumptions.
            let barrier = WalBarrier::default();
            database.attach_wal_barrier(&barrier).unwrap();
            let authority = Arc::new(Mutex::new(database));
            let target = tempfile::tempdir().unwrap();
            let mut index =
                TurnSearchProjection::initialize(target.path(), 16 * 1024 * 1024).unwrap();
            index.require_source_admission(source);
            let projection = Arc::new(Mutex::new(index));
            let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
            let failed = process_turn_search_batch_with_durability(
                &authority,
                &projection,
                scope,
                || false,
                |witness| {
                    assert!(
                        witness.is_some(),
                        "Strict group-commit also needs a witness"
                    );
                    assert!(
                        authority.try_lock().is_ok(),
                        "WAL wait held authority mutex"
                    );
                    assert!(!projection.try_lock().unwrap().owner_admitted(7, 11));
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "injected barrier deadline",
                    ))
                },
            );
            assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::TimedOut);
            let (activation, checkpoint) = {
                let database = authority.lock().unwrap();
                let mut transaction = database.begin(7, 11).unwrap();
                (
                    search_backfill::load_activation(&database, &mut transaction)
                        .unwrap()
                        .unwrap(),
                    search_backfill::load(&database, &mut transaction)
                        .unwrap()
                        .unwrap(),
                )
            };
            assert_eq!(
                projection
                    .lock()
                    .unwrap()
                    .prepare_owner(7, 11, source, Some(activation))
                    .unwrap(),
                (activation, true),
                "failed barrier must not acknowledge projection"
            );
            assert!(checkpoint.complete);
            let result = process_turn_search_batch_with_durability(
                &authority,
                &projection,
                scope,
                || false,
                |witness| {
                    assert!(authority.try_lock().is_ok());
                    assert!(!projection.try_lock().unwrap().owner_admitted(7, 11));
                    let (barrier, captured) = witness.as_ref().unwrap();
                    assert_eq!(
                        barrier
                            .wait_witness(captured, std::time::Instant::now())
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::TimedOut
                    );
                    barrier.sync_for_test(vfs.as_ref())?;
                    // Rotate while this outside-mutex witness is in flight.
                    // Generation-aware waiting must not wait on the new offset.
                    {
                        let mut database = authority.lock().unwrap();
                        let old_path = database.wal_path()?;
                        database.merge_entity_overlay_fully()?;
                        barrier.sync_for_test(vfs.as_ref())?;
                        database.checkpoint_wal_window()?;
                        assert_ne!(database.wal_path()?, old_path);
                    }
                    wait_for_authority_durability(witness)
                },
            )
            .unwrap();
            assert_eq!(result.rebuilt_conversations, 0);
            assert!(projection.lock().unwrap().owner_admitted(7, 11));
            // Capture power loss before destructor CONTROL/WAL flushes.
            let crashed = Arc::new(vfs.fork_durable().unwrap());
            drop(authority);
            drop(projection);
            let recovered =
                AuthorityDatabase::open_with_vfs(Path::new("/source"), crashed).unwrap();
            let mut transaction = recovered.begin(7, 11).unwrap();
            assert_eq!(
                search_backfill::load_activation(&recovered, &mut transaction).unwrap(),
                Some(activation)
            );
            assert_eq!(
                search_backfill::load(&recovered, &mut transaction).unwrap(),
                Some(checkpoint.clone())
            );
            let mut projection =
                TurnSearchProjection::open(target.path(), 16 * 1024 * 1024).unwrap();
            assert_eq!(
                projection
                    .prepare_owner(7, 11, source, Some(activation))
                    .unwrap(),
                (activation, false)
            );

            // Warm launch: no checkpoint generation advance or index rebuild.
            drop(transaction);
            let authority = Arc::new(Mutex::new(recovered));
            let projection = Arc::new(Mutex::new(projection));
            let metrics =
                process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                    .unwrap();
            assert_eq!(metrics.rebuilt_conversations, 0);
            let database = authority.lock().unwrap();
            let mut transaction = database.begin(7, 11).unwrap();
            assert_eq!(
                search_backfill::load(&database, &mut transaction).unwrap(),
                Some(checkpoint)
            );
        }
    }

    #[test]
    fn commit_racing_ready_publication_keeps_coverage_indexing_until_consumed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let authority = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(source.path()).unwrap(),
        ));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let rings = Arc::new(AtomicUsize::new(0));
        let rung = Arc::clone(&rings);
        projection
            .lock()
            .unwrap()
            .install_search_invalidations(Arc::new(crate::search_dirty::SearchInvalidations::new(
                [(7, 11)],
                move |_| {
                    rung.fetch_add(1, Ordering::SeqCst);
                },
            )));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        // The empty listing is already captured when this acknowledged commit
        // lands; the round must not publish READY on its behalf.
        process_turn_search_batch_with_durability(
            &authority,
            &projection,
            scope,
            || false,
            |witness| {
                let mut database = authority.lock().unwrap();
                let mut transaction = database.begin_with_identity_claim_scopes(7, 11)?;
                crate::conversation_header::create(
                    &database,
                    &mut transaction,
                    &CreateRequest {
                        conversation_id: "raced".into(),
                        title: "raceneedle".into(),
                        settings_json: b"{}".to_vec(),
                        created_at_ms: 100,
                        updated_at_ms: 100,
                        committed_at_ms: 100,
                    },
                )?;
                database.commit(transaction)?;
                drop(database);
                wait_for_authority_durability(witness)
            },
        )
        .unwrap();
        assert_eq!(rings.load(Ordering::SeqCst), 1);
        assert!(search(&projection, "raceneedle").is_empty());
        assert!(
            projection.lock().unwrap().owner_indexing(7, 11).unwrap(),
            "READY published for a listing that preceded an acknowledged commit"
        );
        assert_eq!(
            process_turn_search_batch(&authority, &projection, scope)
                .unwrap()
                .rebuilt_conversations,
            1
        );
        assert!(projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        assert_eq!(search(&projection, "raceneedle").len(), 1);
        assert_eq!(
            rings.load(Ordering::SeqCst),
            1,
            "the worker's own ACK commits never ring"
        );
    }

    #[test]
    fn missing_normal_mode_barrier_leaves_both_stores_untouched() {
        use crate::semantic_executor::search_backfill;
        use crate::wal::WalDurability;

        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source.path()).unwrap();
        database.set_wal_durability(WalDurability::Normal).unwrap();
        let wal_bytes = database.wal_len().unwrap();
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let error =
            process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                .unwrap_err();
        assert!(error.to_string().contains("requires a durability barrier"));
        let database = authority.lock().unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        assert_eq!(
            search_backfill::load_activation(&database, &mut transaction).unwrap(),
            None
        );
        assert_eq!(
            search_backfill::load(&database, &mut transaction).unwrap(),
            None
        );
        assert_eq!(database.wal_len().unwrap(), wal_bytes);
        assert_eq!(
            projection
                .lock()
                .unwrap()
                .gram_index_state_for_test(7, 11)
                .unwrap(),
            None
        );
    }

    #[test]
    fn crash_before_activation_barrier_keeps_projection_pending() {
        use crate::semantic_executor::search_backfill;
        use crate::vfs::{DeterministicVfs, Vfs};
        use crate::wal::{WalBarrier, WalDurability};
        use std::path::Path;

        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/source")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/source"), vfs.clone()).unwrap();
        let source = database.authority_uuid();
        database.set_wal_durability(WalDurability::Normal).unwrap();
        let barrier = WalBarrier::default();
        database.attach_wal_barrier(&barrier).unwrap();
        let authority = Arc::new(Mutex::new(database));
        let target = tempfile::tempdir().unwrap();
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        assert!(process_turn_search_batch_with_durability(
            &authority,
            &projection,
            scope,
            || false,
            |_| Err(io::Error::other("power loss before sync"))
        )
        .is_err());
        let activation = {
            let database = authority.lock().unwrap();
            search_backfill::load_activation(&database, &mut database.begin(7, 11).unwrap())
                .unwrap()
                .unwrap()
        };
        let crashed = Arc::new(vfs.fork_durable().unwrap());
        drop(authority);
        drop(projection);
        let recovered = AuthorityDatabase::open_with_vfs(Path::new("/source"), crashed).unwrap();
        let mut transaction = recovered.begin(7, 11).unwrap();
        assert_eq!(
            search_backfill::load_activation(&recovered, &mut transaction).unwrap(),
            None
        );
        assert_eq!(
            search_backfill::load(&recovered, &mut transaction).unwrap(),
            None
        );
        drop(transaction);
        let mut index = TurnSearchProjection::open(target.path(), 16 * 1024 * 1024).unwrap();
        index.require_source_admission(source);
        assert_eq!(
            index.prepare_owner(7, 11, source, None).unwrap(),
            (activation, true)
        );
        assert!(!index.owner_admitted(7, 11));
        let authority = Arc::new(Mutex::new(recovered));
        let projection = Arc::new(Mutex::new(index));
        process_turn_search_batch_with_admission(&authority, &projection, scope, || false).unwrap();
        assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
    }

    #[test]
    fn durable_backfill_retries_after_power_loss_before_projection_ack() {
        use crate::semantic_executor::search_backfill;
        use crate::vfs::{DeterministicVfs, Vfs};
        use crate::wal::{WalBarrier, WalDurability};
        use std::path::Path;

        for mode in [WalDurability::Strict, WalDurability::Normal] {
            let vfs = Arc::new(DeterministicVfs::new(None));
            vfs.create_dir(Path::new("/source")).unwrap();
            vfs.sync_directory(Path::new("/")).unwrap();
            let mut database =
                AuthorityDatabase::initialize_with_vfs(Path::new("/source"), vfs.clone()).unwrap();
            let source = database.authority_uuid();
            database.set_wal_durability(mode).unwrap();
            let barrier = WalBarrier::default();
            database.attach_wal_barrier(&barrier).unwrap();
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: "conversation".into(),
                    title: "durableneedle".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
            let authority = Arc::new(Mutex::new(database));
            let target = tempfile::tempdir().unwrap();
            let mut index =
                TurnSearchProjection::initialize(target.path(), 16 * 1024 * 1024).unwrap();
            index.require_source_admission(source);
            let projection = Arc::new(Mutex::new(index));
            let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
            let failed = process_turn_search_batch_with_durability(
                &authority,
                &projection,
                scope,
                || false,
                |witness| {
                    let database = authority
                        .try_lock()
                        .expect("authority locked during WAL wait");
                    assert_eq!(search_dirty::list(&database, 7, 11)?.len(), 1);
                    assert!(!projection.try_lock().unwrap().owner_admitted(7, 11));
                    drop(database);
                    let (barrier, captured) = witness.unwrap();
                    assert_eq!(
                        barrier
                            .wait_witness(&captured, std::time::Instant::now())
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::TimedOut
                    );
                    barrier.sync_for_test(vfs.as_ref())?;
                    barrier.wait_witness(&captured, std::time::Instant::now())?;
                    // Source rows, activation and invalidations are durable;
                    // the projection has not acknowledged or published them.
                    Err(io::Error::other(
                        "power loss after sync before projection ACK",
                    ))
                },
            );
            assert!(failed.is_err());
            assert!(search(&projection, "durableneedle").is_empty());
            let (activation, checkpoint) = {
                let database = authority.lock().unwrap();
                let mut transaction = database.begin(7, 11).unwrap();
                (
                    search_backfill::load_activation(&database, &mut transaction)
                        .unwrap()
                        .unwrap(),
                    search_backfill::load(&database, &mut transaction)
                        .unwrap()
                        .unwrap(),
                )
            };
            assert!(checkpoint.complete);
            // Fork before Drop: graceful shutdown must not rescue this test.
            let crashed = Arc::new(vfs.fork_durable().unwrap());
            drop(authority);
            drop(projection);
            let recovered =
                AuthorityDatabase::open_with_vfs(Path::new("/source"), crashed).unwrap();
            let mut transaction = recovered.begin(7, 11).unwrap();
            assert_eq!(
                search_backfill::load_activation(&recovered, &mut transaction).unwrap(),
                Some(activation)
            );
            assert_eq!(
                search_backfill::load(&recovered, &mut transaction).unwrap(),
                Some(checkpoint.clone())
            );
            assert_eq!(search_dirty::list(&recovered, 7, 11).unwrap().len(), 1);
            drop(transaction);
            let mut index = TurnSearchProjection::open(target.path(), 16 * 1024 * 1024).unwrap();
            index.require_source_admission(source);
            assert_eq!(
                index
                    .prepare_owner(7, 11, source, Some(activation))
                    .unwrap(),
                (activation, true)
            );
            assert!(!index.owner_admitted(7, 11));
            let authority = Arc::new(Mutex::new(recovered));
            let projection = Arc::new(Mutex::new(index));
            let rebuilt =
                process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                    .unwrap();
            assert_eq!(rebuilt.rebuilt_conversations, 1);
            process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                .unwrap();
            assert_eq!(search(&projection, "durableneedle").len(), 1);
            assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
            let database = authority.lock().unwrap();
            let mut transaction = database.begin(7, 11).unwrap();
            assert_eq!(
                search_backfill::load(&database, &mut transaction).unwrap(),
                Some(checkpoint)
            );
            assert!(search_dirty::list(&database, 7, 11).unwrap().is_empty());
        }
    }

    #[test]
    fn returning_to_a_after_b_drains_edits_and_deletes_rebuilds_stale_rows() {
        use crate::conversation_header::{self, MetadataUpdateRequest};
        use crate::semantic_executor::search_backfill;

        let source_dir = tempfile::tempdir().unwrap();
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        let source = database.authority_uuid();
        for id in ["edited", "deleted"] {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: id.into(),
                    title: "oldneedle".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        let authority = Arc::new(Mutex::new(database));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let activate = |path: &std::path::Path| {
            let mut index = TurnSearchProjection::initialize(path, 16 * 1024 * 1024).unwrap();
            index.require_source_admission(source);
            let projection = Arc::new(Mutex::new(index));
            for _ in 0..3 {
                process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                    .unwrap();
            }
            assert_eq!(search(&projection, "oldneedle").len(), 2);
            projection
        };
        let a = activate(a_dir.path());
        let a_activation = {
            let database = authority.lock().unwrap();
            search_backfill::load_activation(&database, &mut database.begin(7, 11).unwrap())
                .unwrap()
        };
        drop(a);
        let b = activate(b_dir.path());
        {
            let mut database = authority.lock().unwrap();
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            conversation_header::update_metadata(
                &database,
                &mut transaction,
                &MetadataUpdateRequest {
                    conversation_id: "edited".into(),
                    title: Some("newneedle".into()),
                    expected_title: None,
                    updated_at_ms: Some(200),
                    committed_at_ms: 200,
                },
            )
            .unwrap();
            conversation_header::delete(
                &mut database,
                &mut transaction,
                &DeleteRequest {
                    conversation_id: "deleted".into(),
                    deleted_at_ms: 200,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        for _ in 0..3 {
            process_turn_search_batch_with_admission(&authority, &b, scope, || false).unwrap();
        }
        assert!(search(&b, "oldneedle").is_empty());
        assert_eq!(search(&b, "newneedle").len(), 1);
        let b_activation = {
            let database = authority.lock().unwrap();
            assert!(search_dirty::list(&database, 7, 11).unwrap().is_empty());
            search_backfill::load_activation(&database, &mut database.begin(7, 11).unwrap())
                .unwrap()
        };
        assert_ne!(b_activation, a_activation);
        drop(b);
        // Reproduce the pre-fix trust error: A still opens with exactly the
        // same source UUID/format and READY rows, but B consumed every token.
        let a = Arc::new(Mutex::new(
            TurnSearchProjection::open(a_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        assert_eq!(search(&a, "oldneedle").len(), 2);
        assert!(search(&a, "newneedle").is_empty());
        assert!(!a.lock().unwrap().owner_indexing(7, 11).unwrap());
        a.lock().unwrap().require_source_admission(source);
        assert!(search(&a, "oldneedle").is_empty());
        for _ in 0..3 {
            process_turn_search_batch_with_admission(&authority, &a, scope, || false).unwrap();
        }
        assert!(search(&a, "oldneedle").is_empty());
        assert_eq!(search(&a, "newneedle").len(), 1);
        assert!(!a.lock().unwrap().owner_indexing(7, 11).unwrap());
        let database = authority.lock().unwrap();
        let returned =
            search_backfill::load_activation(&database, &mut database.begin(7, 11).unwrap())
                .unwrap();
        assert_ne!(returned, a_activation);
        assert_ne!(returned, b_activation);
        assert!(search_dirty::list(&database, 7, 11).unwrap().is_empty());
    }

    #[test]
    fn warm_reopen_does_no_rebuild_or_authority_commit_for_nonempty_owner() {
        use crate::semantic_executor::search_backfill;

        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        // More than two source pages catches repeated invalidation/rebuilds
        // caused by draining existing dirty work before advancing the cursor.
        let count = search_backfill::SOURCE_PAGE_ROWS * 2 + 3;
        for index in 0..count {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: format!("c{index:03}"),
                    title: "warmneedle".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        let source = database.authority_uuid();
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let mut rebuilt = 0;
        for _ in 0..8 {
            rebuilt +=
                process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                    .unwrap()
                    .rebuilt_conversations;
            if !projection.lock().unwrap().owner_indexing(7, 11).unwrap() {
                break;
            }
        }
        assert_eq!(
            rebuilt, count as u64,
            "cold backfill must rebuild each header only once"
        );
        assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        let checkpoint = {
            let database = authority.lock().unwrap();
            let mut transaction = database.begin(7, 11).unwrap();
            search_backfill::load(&database, &mut transaction)
                .unwrap()
                .unwrap()
        };
        drop(authority);
        drop(projection);
        let authority = Arc::new(Mutex::new(
            AuthorityDatabase::open(source_dir.path()).unwrap(),
        ));

        let wal_bytes = authority.lock().unwrap().wal_len().unwrap();
        let mut index = TurnSearchProjection::open(target_dir.path(), 16 * 1024 * 1024).unwrap();
        index.require_source_admission(source);
        let projection = Arc::new(Mutex::new(index));
        for _ in 0..3 {
            let result =
                process_turn_search_batch_with_admission(&authority, &projection, scope, || false)
                    .unwrap();
            assert_eq!(result.rebuilt_conversations, 0);
            assert_eq!(result.dirty_conversations, 0);
        }
        assert_eq!(search(&projection, "warmneedle").len(), count);
        assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        let database = authority.lock().unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        assert_eq!(
            search_backfill::load(&database, &mut transaction).unwrap(),
            Some(checkpoint)
        );
        assert_eq!(database.wal_len().unwrap(), wal_bytes);
    }

    #[test]
    fn one_fairness_permit_finishes_a_bounded_batch_under_continuous_reads() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        for id in ["first", "second"] {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: id.into(),
                    title: "needle".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        // Foreground polling remains hot: exactly one maintenance permit is
        // available. Both conversations must publish and ACK in that slice.
        let deferred =
            process_turn_search_batch_with_admission(&authority, &projection, scope, || true)
                .unwrap();
        assert_eq!(deferred.foreground_deferrals, 1);
        assert_eq!(deferred.dirty_conversations, 2);
        assert_eq!(deferred.rebuilt_conversations, 0);
        let mut permits = 1;
        let result =
            process_turn_search_batch_with_admission(&authority, &projection, scope, || {
                let defer = permits == 0;
                permits = 0;
                defer
            })
            .unwrap();
        assert_eq!(result.rebuilt_conversations, 2);
        assert_eq!(result.foreground_deferrals, 0);
        assert!(search_dirty::list(&authority.lock().unwrap(), 7, 11)
            .unwrap()
            .is_empty());
        let drained =
            process_turn_search_batch_with_admission(&authority, &projection, scope, || true)
                .unwrap();
        assert_eq!(drained.foreground_deferrals, 0);
        assert_eq!(drained.dirty_conversations, 0);
    }

    #[test]
    fn explicit_batch_is_not_deferred_by_process_wide_foreground_pressure() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut transaction,
            &CreateRequest {
                conversation_id: "conversation".into(),
                title: "needle".into(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 100,
                updated_at_ms: 100,
                committed_at_ms: 100,
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        // The batch blocks on the held projection while an unrelated
        // foreground admission wait spans its first 300 ms: process-wide
        // write pressure that this caller never asked to yield to.
        let held = projection.lock().unwrap();
        let foreground_wait = crate::fsync_stats::ForegroundWait::start();
        let batch = {
            let (authority, projection) = (Arc::clone(&authority), Arc::clone(&projection));
            std::thread::spawn(move || process_turn_search_batch(&authority, &projection, scope))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(foreground_wait);
        drop(held);
        let metrics = batch.join().unwrap().unwrap();
        assert_eq!(metrics.foreground_deferrals, 0);
        assert_eq!(metrics.rebuilt_conversations, 1);
        assert!(search_dirty::list(&authority.lock().unwrap(), 7, 11)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn backfill_publishes_the_gram_index_once_drained() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: "conversation".into(),
                    title: "fixture".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        for index in 0..4u32 {
            append_turn(
                &mut database,
                &format!("turn-{index}"),
                "human",
                "main",
                "completed",
                serde_json::json!({"content": format!("needle body {index}")}),
                200,
            );
        }
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        // Before any round the owner has no gram state: the reader walks.
        assert_eq!(
            projection
                .lock()
                .unwrap()
                .gram_index_state_for_test(7, 11)
                .unwrap(),
            None
        );
        for _ in 0..16 {
            let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
            if metrics.dirty_conversations == 0
                && !projection.lock().unwrap().owner_indexing(7, 11).unwrap()
            {
                break;
            }
        }
        assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        assert_eq!(
            projection
                .lock()
                .unwrap()
                .gram_index_state_for_test(7, 11)
                .unwrap(),
            Some(1),
            "a fully drained backfill must publish the gram index"
        );
        for _ in 0..4 {
            assert_eq!(search(&projection, "needle body").len(), 1);
        }
        // Incremental rebuilds keep the published state and exact results.
        append_turn(
            &mut authority.lock().unwrap(),
            "turn-extra",
            "human",
            "main",
            "completed",
            serde_json::json!({"content": "needle body extra"}),
            300,
        );
        for _ in 0..16 {
            let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
            if metrics.dirty_conversations == 0 {
                break;
            }
        }
        assert_eq!(
            projection
                .lock()
                .unwrap()
                .gram_index_state_for_test(7, 11)
                .unwrap(),
            Some(1)
        );
        assert_eq!(search(&projection, "needle body").len(), 1);
    }

    #[test]
    fn previous_format_projection_rebuilds_instead_of_failing_every_round() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: "conversation".into(),
                    title: "fixture".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        append_turn(
            &mut database,
            "turn-before",
            "human",
            "main",
            "completed",
            serde_json::json!({"content": "indexed before upgrade"}),
            200,
        );
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let drain = || {
            for _ in 0..16 {
                let metrics = process_turn_search_batch(&authority, &projection, scope)
                    .unwrap_or_else(|error| panic!("search round failed: {error}"));
                if metrics.dirty_conversations == 0
                    && !projection.lock().unwrap().owner_indexing(7, 11).unwrap()
                {
                    return;
                }
            }
            panic!("search maintenance did not drain");
        };
        drain();
        assert_eq!(search(&projection, "indexed before upgrade").len(), 1);
        // The owner was indexed by the previous binary, whose projection format
        // the current reader no longer decodes.
        let previous = crate::generated_conversation_search::PROJECTION_FORMAT_VERSION - 1;
        projection
            .lock()
            .unwrap()
            .set_format_marker_version_for_test(7, 11, previous)
            .unwrap();
        append_turn(
            &mut authority.lock().unwrap(),
            "turn-after",
            "human",
            "main",
            "completed",
            serde_json::json!({"content": "indexed after upgrade"}),
            300,
        );
        drain();
        assert_eq!(search(&projection, "indexed before upgrade").len(), 1);
        assert_eq!(search(&projection, "indexed after upgrade").len(), 1);
        assert_eq!(
            projection
                .lock()
                .unwrap()
                .gram_index_state_for_test(7, 11)
                .unwrap(),
            Some(1),
            "the rebuilt owner must republish its gram index"
        );
    }

    #[test]
    fn initial_backfill_and_dirty_queue_rebuild_each_conversation_once() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        let count = search_dirty::DIRTY_BATCH * 2 + 1;
        for index in 0..count {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: format!("conversation-{index:03}"),
                    title: "backfill fixture".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        // Existing dirty tokens and a fresh disposable projection must converge
        // without first publishing the entire corpus and then rebuilding it.
        for epoch in 0..2 {
            if epoch != 0 {
                schedule_owner_search_backfill(&mut authority.lock().unwrap(), scope).unwrap();
            }
            let mut rebuilt = 0;
            for _ in 0..count {
                let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
                assert!(metrics.dirty_conversations <= search_dirty::DIRTY_BATCH as u64);
                rebuilt += metrics.rebuilt_conversations;
                assert_eq!(
                    authority
                        .lock()
                        .unwrap()
                        .snapshot_pin_metrics()
                        .unwrap()
                        .active_handles,
                    0
                );
                if metrics.dirty_conversations == 0 {
                    break;
                }
            }
            assert_eq!(
                rebuilt, count as u64,
                "each explicit backfill rebuilds exactly once"
            );
            assert_eq!(search(&projection, "backfill fixture").len(), count);
            let database = authority.lock().unwrap();
            assert!(search_dirty::list(&database, 7, 11).unwrap().is_empty());
            let mut transaction = database.begin(7, 11).unwrap();
            assert!(
                crate::semantic_executor::search_backfill::load(&database, &mut transaction)
                    .unwrap()
                    .unwrap()
                    .complete
            );
        }
    }

    #[test]
    fn backfill_cursor_preserves_new_and_deleted_conversations_across_rounds() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        let create = |database: &mut AuthorityDatabase, id: &str| {
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                database,
                &mut transaction,
                &CreateRequest {
                    conversation_id: id.into(),
                    title: "cursor fixture".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        };
        let count = search_dirty::DIRTY_BATCH * 2 + 1;
        for index in 0..count {
            create(&mut database, &format!("conversation-{index:03}"));
        }
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 16 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let first = process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert_eq!(
            first.rebuilt_conversations,
            search_dirty::DIRTY_BATCH as u64
        );
        assert!(projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        {
            let mut database = authority.lock().unwrap();
            create(&mut database, "aaa-new-before-cursor");
            create(&mut database, "zzz-new-after-cursor");
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::delete(
                &mut database,
                &mut transaction,
                &DeleteRequest {
                    conversation_id: format!("conversation-{:03}", count - 1),
                    deleted_at_ms: 200,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }
        // A busy foreground round leaves both the durable cursor and tokens
        // intact. The next round must pick up mutations on either side.
        let foreground = authority.lock().unwrap();
        let deferred = process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert_eq!(deferred.foreground_deferrals, 1);
        drop(foreground);
        let mut rebuilt = first.rebuilt_conversations;
        let mut removed = 0;
        for _ in 0..count {
            let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
            rebuilt += metrics.rebuilt_conversations;
            removed += metrics.removed_conversations;
            if !projection.lock().unwrap().owner_indexing(7, 11).unwrap() {
                break;
            }
        }
        assert_eq!(rebuilt, (count + 1) as u64);
        assert_eq!(removed, 1);
        let hits = search(&projection, "cursor fixture");
        assert_eq!(hits.len(), count + 1);
        assert_eq!(search(&projection, "aaa-new-before-cursor").len(), 1);
        assert_eq!(search(&projection, "zzz-new-after-cursor").len(), 1);
        assert!(search(&projection, &format!("conversation-{:03}", count - 1)).is_empty());
        assert!(!projection.lock().unwrap().owner_indexing(7, 11).unwrap());
        let database = authority.lock().unwrap();
        assert!(search_dirty::list(&database, 7, 11).unwrap().is_empty());
        assert_eq!(database.snapshot_pin_metrics().unwrap().active_handles, 0);
    }

    #[test]
    fn archive_lifecycle_and_published_retry_preserve_search_coverage() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(source_dir.path()).unwrap();
        let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut transaction,
            &CreateRequest {
                conversation_id: "conversation".into(),
                title: "header".into(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 100,
                updated_at_ms: 100,
                committed_at_ms: 100,
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(target_dir.path(), 64 * 1024 * 1024).unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        process_turn_search_batch(&authority, &projection, scope).unwrap();
        for (id, text, oversized) in [
            ("small", "archive-only".to_owned(), false),
            (
                "large",
                "x".repeat(crate::generated_conversation_search::SOURCE_PAGE_BYTES + 1),
                true,
            ),
        ] {
            let mut database = authority.lock().unwrap();
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::compaction_archive::create(
                &database,
                &mut transaction,
                &crate::compaction_archive::CreateRequest {
                    archive_id: id.into(),
                    conversation_id: "conversation".into(),
                    archive_scope: String::new(),
                    messages_json: serde_json::to_vec(
                        &serde_json::json!([{"role":"user","originalContent":text}]),
                    )
                    .unwrap(),
                    summary: String::new(),
                    receipt_json: b"{}".to_vec(),
                    trigger: "test".into(),
                    task_id: String::new(),
                    round_num: 0,
                    model: String::new(),
                    tokens_before: 1,
                    tokens_after: 0,
                    msgs_before: 1,
                    msgs_after: 0,
                    reason: String::new(),
                    created_at_ms: 200,
                    committed_at_ms: 200,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
            let dirty = search_dirty::list(&database, 7, 11).unwrap();
            drop(database);
            let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
            assert_eq!(metrics.rebuilt_conversations, 1);
            assert_eq!(
                projection.lock().unwrap().source_incomplete(7, 11).unwrap(),
                oversized
            );
            if !oversized {
                let hit = search(&projection, "archive-only");
                assert_eq!(hit.len(), 1);
                assert_eq!(hit[0].match_field, "originalContent");
                // Repeat the exact work after an ambiguous ACK. Published
                // content is reused rather than deleted/rebuilt under its ID.
                let replica = authority.lock().unwrap().build_read_replica().unwrap();
                let source = replica.begin(7, 11).unwrap();
                let mut retry_metrics = TurnSearchWorkerMetrics::default();
                assert!(process_conversation(
                    &authority,
                    &projection,
                    scope,
                    &dirty[0],
                    source,
                    &mut retry_metrics,
                    &replica,
                    &|| false,
                )
                .unwrap());
                assert_eq!(retry_metrics.rebuilt_conversations, 0);
            }
            let mut database = authority.lock().unwrap();
            let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::compaction_archive::prune(&database, &mut transaction, "conversation", "", 0)
                .unwrap();
            database.commit(transaction).unwrap();
            drop(database);
            process_turn_search_batch(&authority, &projection, scope).unwrap();
            assert!(search(&projection, "archive-only").is_empty());
            assert!(!projection.lock().unwrap().source_incomplete(7, 11).unwrap());
        }
    }

    fn append_turn(
        database: &mut AuthorityDatabase,
        turn_id: &str,
        actor: &str,
        lane_id: &str,
        status: &str,
        projection_json: serde_json::Value,
        timestamp: u64,
    ) {
        let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        turn::append_settled(
            database,
            &mut transaction,
            &AppendSettledRequest {
                conversation_id: "conversation".to_owned(),
                actor: actor.to_owned(),
                status: status.to_owned(),
                projection_json: serde_json::to_vec(&projection_json).unwrap(),
                projection_timestamp: None,
                settlement_json: br#"{"outcome":"completed"}"#.to_vec(),
                lane_id: lane_id.to_owned(),
                command_id: format!("command-{turn_id}"),
                kind: "message".to_owned(),
                run_id: String::new(),
                turn_id: turn_id.to_owned(),
                attempt_id: None,
                created_at_ms: timestamp,
                committed_at_ms: timestamp,
                defaults: TurnDefaults {
                    allow_create: false,
                    title: String::new(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: timestamp,
                },
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
    }

    fn search(
        projection: &Arc<Mutex<TurnSearchProjection>>,
        query: &str,
    ) -> Vec<crate::turn_search_projection::ConversationSearchHit> {
        projection
            .lock()
            .unwrap()
            .search(&ConversationSearchRequest {
                tenant_id: 7,
                owner_user_id: 11,
                query: query.to_owned(),
                limit: 50,
                snippet_radius: 10,
            })
            .unwrap()
    }

    #[test]
    fn batch_rebuilds_settled_main_turns_acks_tokens_and_removes_deleted_header() {
        let authority_directory = tempfile::tempdir().unwrap();
        let projection_directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(authority_directory.path()).unwrap();
        let mut create = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut create,
            &CreateRequest {
                conversation_id: "conversation".to_owned(),
                title: "title".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 100,
                updated_at_ms: 100,
                committed_at_ms: 100,
            },
        )
        .unwrap();
        database.commit(create).unwrap();
        append_turn(
            &mut database,
            "main",
            "assistant",
            "main",
            "completed",
            serde_json::json!({
                "content": "primary searchable phrase",
                "thinking": "reasoning token",
                "translatedContent": "翻译命中",
                "originalContent": "original token"
            }),
            200,
        );
        append_turn(
            &mut database,
            "branch",
            "assistant",
            "branch-a",
            "completed",
            serde_json::json!({"content": "branch must stay hidden"}),
            300,
        );
        append_turn(
            &mut database,
            "running",
            "assistant",
            "main",
            "running",
            serde_json::json!({"content": "running must stay hidden"}),
            400,
        );
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(projection_directory.path(), 16 * 1024 * 1024)
                .unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();

        let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert_eq!(metrics.dirty_conversations, 1);
        assert_eq!(metrics.rebuilt_conversations, 1);
        assert_eq!(metrics.indexed_turns, 1);
        assert_eq!(metrics.acknowledged_tokens, 2);
        assert_eq!(
            search_dirty::list(&authority.lock().unwrap(), 7, 11).unwrap(),
            []
        );
        for query in ["searchable", "reasoning", "翻译", "original"] {
            assert_eq!(search(&projection, query).len(), 1);
        }
        for query in ["branch must", "running must"] {
            assert!(search(&projection, query).is_empty());
        }

        // A clean authority still rebuilds a disposable empty projection when
        // explicitly scheduled. The ordinary bounded worker consumes the page.
        projection
            .lock()
            .unwrap()
            .remove_conversation(7, 11, "conversation")
            .unwrap();
        assert!(search(&projection, "searchable").is_empty());
        schedule_owner_search_backfill(&mut authority.lock().unwrap(), scope).unwrap();
        let rebuilt = process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert_eq!(rebuilt.rebuilt_conversations, 1);
        assert_eq!(search(&projection, "searchable").len(), 1);
        assert_eq!(
            process_turn_search_batch(&authority, &projection, scope)
                .unwrap()
                .dirty_conversations,
            0
        );

        let mut database = authority.lock().unwrap();
        let mut delete = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::delete(
            &mut database,
            &mut delete,
            &DeleteRequest {
                conversation_id: "conversation".to_owned(),
                deleted_at_ms: 500,
            },
        )
        .unwrap();
        database.commit(delete).unwrap();
        drop(database);
        assert_eq!(
            search_dirty::list(&authority.lock().unwrap(), 7, 11)
                .unwrap()
                .len(),
            1
        );

        let removed = process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert_eq!(removed.removed_conversations, 1);
        assert!(search(&projection, "searchable").is_empty());
        assert_eq!(
            search_dirty::list(&authority.lock().unwrap(), 7, 11).unwrap(),
            []
        );
    }
    #[test]
    fn process_conversation_reads_run_entirely_off_the_foreground_authority() {
        // 2026-09-22 FUSE bench: one cold 8-row source page held the
        // authority for ~0.5 s and serialized swarm writers behind it.
        // Source reads now run on a pinned read replica; a foreground writer
        // holding the authority defers only the final acknowledge, never the
        // rebuild's page reads.
        let authority_directory = tempfile::tempdir().unwrap();
        let projection_directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(authority_directory.path()).unwrap();
        {
            let mut create = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            crate::conversation_header::create(
                &database,
                &mut create,
                &CreateRequest {
                    conversation_id: "conversation".to_owned(),
                    title: "replica fixture".into(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    committed_at_ms: 100,
                },
            )
            .unwrap();
            database.commit(create).unwrap();
        }
        append_turn(
            &mut database,
            "turn-1",
            "human",
            "main",
            "completed",
            serde_json::json!({"content": "needle replica"}),
            200,
        );
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize(projection_directory.path(), 16 * 1024 * 1024)
                .unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        let replica = authority.lock().unwrap().build_read_replica().unwrap();
        let dirty = search_dirty::list(&authority.lock().unwrap(), 7, 11)
            .unwrap()
            .into_iter()
            .next()
            .expect("the settled append leaves a dirty token");
        let source = replica.begin(7, 11).unwrap();
        let mut metrics = TurnSearchWorkerMetrics::default();
        let guard = authority.lock().unwrap();
        let done = process_conversation(
            &authority,
            &projection,
            scope,
            &dirty,
            source,
            &mut metrics,
            &replica,
            &|| false,
        )
        .unwrap();
        assert!(!done, "the acknowledge defers while the writer is held");
        assert_eq!(metrics.rebuilt_conversations, 1);
        assert!(metrics.source_pages > 0, "source reads ran off-mutex");
        assert_eq!(metrics.acknowledged_tokens, 0);
        drop(guard);
        assert_eq!(search(&projection, "needle replica").len(), 1);
        // With the writer free, the exact-token acknowledge lands and the
        // conversation leaves the dirty set.
        let source = replica.begin(7, 11).unwrap();
        let done = process_conversation(
            &authority,
            &projection,
            scope,
            &dirty,
            source,
            &mut metrics,
            &replica,
            &|| false,
        )
        .unwrap();
        assert!(done);
        assert_eq!(metrics.acknowledged_tokens, dirty.tokens.len() as u64);
        assert!(search_dirty::list(&authority.lock().unwrap(), 7, 11)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn search_batch_syncs_projection_once_and_acknowledges_all_dirty_conversations_together() {
        use crate::vfs::Vfs;
        use std::sync::atomic::{AtomicU64, Ordering};
        struct SyncCountingVfs {
            inner: Arc<crate::vfs::DeterministicVfs>,
            syncs: Arc<AtomicU64>,
        }
        struct SyncCountingFile {
            inner: Box<dyn crate::vfs::VfsFile>,
            syncs: Arc<AtomicU64>,
        }
        impl crate::vfs::VfsFile for SyncCountingFile {
            fn len(&self) -> io::Result<u64> {
                self.inner.len()
            }
            fn read_all(&mut self, maximum: usize) -> io::Result<Vec<u8>> {
                self.inner.read_all(maximum)
            }
            fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
                self.inner.read_exact_at(offset, bytes)
            }
            fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
                self.inner.write_all_at(offset, bytes)
            }
            fn set_len(&mut self, length: u64) -> io::Result<()> {
                self.inner.set_len(length)
            }
            fn sync_data(&mut self) -> io::Result<()> {
                self.syncs.fetch_add(1, Ordering::Relaxed);
                self.inner.sync_data()
            }
            fn sync_all(&mut self) -> io::Result<()> {
                self.syncs.fetch_add(1, Ordering::Relaxed);
                self.inner.sync_all()
            }
            fn try_lock_exclusive(&mut self) -> io::Result<()> {
                self.inner.try_lock_exclusive()
            }
        }
        impl crate::vfs::Vfs for SyncCountingVfs {
            fn filesystem_capacity(
                &self,
                path: &std::path::Path,
            ) -> io::Result<crate::vfs::FilesystemCapacity> {
                self.inner.filesystem_capacity(path)
            }
            fn open(
                &self,
                path: &std::path::Path,
                request: crate::vfs::OpenRequest,
            ) -> io::Result<Box<dyn crate::vfs::VfsFile>> {
                Ok(Box::new(SyncCountingFile {
                    inner: self.inner.open(path, request)?,
                    syncs: Arc::clone(&self.syncs),
                }))
            }
            fn create_dir(&self, path: &std::path::Path) -> io::Result<()> {
                self.inner.create_dir(path)
            }
            fn rename(&self, src: &std::path::Path, dst: &std::path::Path) -> io::Result<()> {
                self.inner.rename(src, dst)
            }
            fn remove_file(&self, path: &std::path::Path) -> io::Result<()> {
                self.inner.remove_file(path)
            }
            fn metadata(&self, path: &std::path::Path) -> io::Result<crate::vfs::FileKind> {
                self.inner.metadata(path)
            }
            fn read_directory(
                &self,
                path: &std::path::Path,
            ) -> io::Result<Vec<std::path::PathBuf>> {
                self.inner.read_directory(path)
            }
            fn read_directory_bounded(
                &self,
                path: &std::path::Path,
                maximum: usize,
            ) -> io::Result<crate::vfs::BoundedDirectoryEntries> {
                self.inner.read_directory_bounded(path, maximum)
            }
            fn match_directory_prefix_bounded(
                &self,
                path: &std::path::Path,
                prefix: &str,
                maximum: usize,
                matches: usize,
            ) -> io::Result<crate::vfs::BoundedDirectoryMatches> {
                self.inner
                    .match_directory_prefix_bounded(path, prefix, maximum, matches)
            }
            fn sync_directory(&self, path: &std::path::Path) -> io::Result<()> {
                self.inner.sync_directory(path)
            }
        }

        let auth_inner = Arc::new(crate::vfs::DeterministicVfs::new(None));
        auth_inner
            .create_dir(std::path::Path::new("/auth"))
            .unwrap();
        auth_inner
            .sync_directory(std::path::Path::new("/"))
            .unwrap();
        let auth_syncs = Arc::new(AtomicU64::new(0));
        let auth_vfs: Arc<dyn crate::vfs::Vfs> = Arc::new(SyncCountingVfs {
            inner: Arc::clone(&auth_inner),
            syncs: Arc::clone(&auth_syncs),
        });

        let proj_inner = Arc::new(crate::vfs::DeterministicVfs::new(None));
        proj_inner
            .create_dir(std::path::Path::new("/proj"))
            .unwrap();
        proj_inner
            .sync_directory(std::path::Path::new("/"))
            .unwrap();
        let proj_syncs = Arc::new(AtomicU64::new(0));
        let proj_vfs: Arc<dyn crate::vfs::Vfs> = Arc::new(SyncCountingVfs {
            inner: Arc::clone(&proj_inner),
            syncs: Arc::clone(&proj_syncs),
        });

        let database =
            AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/auth"), auth_vfs)
                .unwrap();
        let authority = Arc::new(Mutex::new(database));
        let projection = Arc::new(Mutex::new(
            TurnSearchProjection::initialize_with_vfs(
                std::path::Path::new("/proj"),
                proj_vfs,
                16 * 1024 * 1024,
            )
            .unwrap(),
        ));
        let scope = crate::maintenance::MaintenanceScope::new(7, 11).unwrap();
        // Complete initial activation/backfill once.
        process_turn_search_batch(&authority, &projection, scope).unwrap();

        // Create 8 dirty conversations.
        {
            let mut db = authority.lock().unwrap();
            for index in 0..8 {
                let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
                crate::conversation_header::create(
                    &db,
                    &mut tx,
                    &CreateRequest {
                        conversation_id: format!("batch-conv-{index}"),
                        title: format!("batchneedle {index}"),
                        settings_json: b"{}".to_vec(),
                        created_at_ms: 100 + index,
                        updated_at_ms: 100 + index,
                        committed_at_ms: 100 + index,
                    },
                )
                .unwrap();
                db.commit(tx).unwrap();
            }
        }
        auth_syncs.store(0, Ordering::Relaxed);
        proj_syncs.store(0, Ordering::Relaxed);

        let metrics = process_turn_search_batch(&authority, &projection, scope).unwrap();
        assert_eq!(metrics.rebuilt_conversations, 8);
        assert_eq!(metrics.acknowledged_tokens, 8);
        // Batched sync: O(1) projection syncs across all 8 conversations (instead
        // of >= 2 per conversation) and a single batched authority ack sync.
        let p_syncs = proj_syncs.load(Ordering::Relaxed);
        let a_syncs = auth_syncs.load(Ordering::Relaxed);
        assert!(
            p_syncs <= 4,
            "expected O(1) batched projection syncs for 8 conversations, got {p_syncs} (auth={a_syncs})"
        );
        assert!(
            a_syncs <= 2,
            "expected single batched authority ack sync for 8 conversations, got {a_syncs}"
        );
        assert!(search_dirty::list(&authority.lock().unwrap(), 7, 11)
            .unwrap()
            .is_empty());
        assert_eq!(search(&projection, "batchneedle").len(), 8);
    }
    /// The search worker shares the foreground WAL barrier's liveness contract.
    /// A live fsync slower than five seconds is still covered: the batch waits
    /// for the barrier instead of failing at a private 5 s deadline and
    /// rebuilding its page-sized work.
    #[test]
    fn search_durability_wait_survives_a_wal_sync_slower_than_five_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = Arc::new(crate::test_wal_gate_vfs::WalGateVfs::new(Arc::new(
            crate::vfs::RealVfs,
        )));
        let path = dir.path().join("active.wal");
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        let (barrier, _driver) = crate::wal::WalBarrierDriver::start_buffered(
            vfs.clone(),
            path,
            crate::wal::WalDurability::Strict,
            std::time::Duration::from_millis(1),
            0,
        )
        .unwrap();
        let witness = barrier.witness(64).unwrap();
        let (_entered, release) = vfs.block_next_wal_sync();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5300));
            let _ = release.send(());
        });
        barrier.note_appended(64);
        wait_for_authority_durability(Some((barrier, witness)))
            .expect("a live WAL fsync slower than five seconds must be waited out");
        releaser.join().unwrap();
    }
}
