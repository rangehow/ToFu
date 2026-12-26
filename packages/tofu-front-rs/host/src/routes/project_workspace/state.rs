//! Instance-scoped per-`(tenant_id, owner_user_id)` workspace snapshot and
//! write-radar state owned by [`NativeRoutes`](crate::routes::NativeRoutes).
//!
//! Eliminates process-global `OnceLock` singletons so distinct users, tenants,
//! and host instances never clobber or leak each other's active workspace roots.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::GITIGNORE_REGISTRY_MAX_BASES;

pub(super) type OwnerWorkspaceKey = (String, i64);

#[derive(Default, Clone)]
pub(super) struct WorkspaceSnapshot {
    pub(super) primary: Option<PathBuf>,
    pub(super) extra_roots: Vec<PathBuf>,
    pub(super) readonly_roots: HashSet<PathBuf>,
    pub(super) file_count: usize,
    pub(super) dir_count: usize,
    pub(super) total_size: u64,
    pub(super) languages: BTreeMap<String, usize>,
    pub(super) scanned_at: f64,
    pub(super) session_id: Option<String>,
    pub(super) modifications_count: usize,
}

#[derive(Default)]
struct WorkspaceStoreInner {
    next_seq: u64,
    entries: HashMap<OwnerWorkspaceKey, (u64, WorkspaceSnapshot)>,
}

impl WorkspaceStoreInner {
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn evict_if_full(&mut self, incoming_key: &OwnerWorkspaceKey) {
        if self.entries.contains_key(incoming_key) {
            return;
        }
        while self.entries.len() >= GITIGNORE_REGISTRY_MAX_BASES {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&evict_key);
        }
    }
}

/// Instance-scoped active workspace snapshots keyed by `(tenant_id, owner_id)`.
#[derive(Clone, Default)]
pub(crate) struct WorkspaceSnapshotStore {
    inner: Arc<Mutex<WorkspaceStoreInner>>,
}

impl WorkspaceSnapshotStore {
    pub(super) fn get(&self, key: &OwnerWorkspaceKey) -> WorkspaceSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let seq = guard.alloc_seq();
        match guard.entries.get_mut(key) {
            Some((last_seq, snap)) => {
                *last_seq = seq;
                snap.clone()
            }
            None => WorkspaceSnapshot::default(),
        }
    }

    pub(super) fn update<F, R>(&self, key: OwnerWorkspaceKey, f: F) -> R
    where
        F: FnOnce(&mut WorkspaceSnapshot) -> R,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.evict_if_full(&key);
        let seq = guard.alloc_seq();
        let entry = guard
            .entries
            .entry(key)
            .or_insert_with(|| (seq, WorkspaceSnapshot::default()));
        entry.0 = seq;
        f(&mut entry.1)
    }

    pub(super) fn clear(&self, key: &OwnerWorkspaceKey) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.entries.remove(key);
    }
}

#[derive(Default)]
struct RadarStoreInner {
    next_seq: u64,
    entries: HashMap<OwnerWorkspaceKey, (u64, Arc<tofu_project::green_spine::IntegrationRadar>)>,
}

/// Instance-scoped per-`(tenant_id, owner_id)` integration write radars.
#[derive(Clone, Default)]
pub(crate) struct OwnerWriteRadars {
    inner: Arc<Mutex<RadarStoreInner>>,
}

impl OwnerWriteRadars {
    pub(super) fn get_or_create(
        &self,
        key: OwnerWorkspaceKey,
    ) -> Arc<tofu_project::green_spine::IntegrationRadar> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.entries.contains_key(&key) {
            while guard.entries.len() >= GITIGNORE_REGISTRY_MAX_BASES {
                let Some(evict_key) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, (seq, _))| *seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.entries.remove(&evict_key);
            }
        }
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let seq = guard.next_seq;
        let entry = guard.entries.entry(key).or_insert_with(|| {
            (
                seq,
                Arc::new(tofu_project::green_spine::IntegrationRadar::default()),
            )
        });
        entry.0 = seq;
        Arc::clone(&entry.1)
    }
}

#[derive(Default)]
pub(super) struct OwnerGitignoreState {
    pub(super) registry: tofu_project::gitignore_suggest::GitignoreSuggestionRegistry,
    pub(super) dismissed: HashMap<String, (u64, HashSet<String>)>,
    dismissed_seq: u64,
    last_used_seq: u64,
}

impl OwnerGitignoreState {
    pub(super) fn dismissed_entry_mut(&mut self, base: String) -> &mut HashSet<String> {
        if !self.dismissed.contains_key(&base) {
            while self.dismissed.len() >= GITIGNORE_REGISTRY_MAX_BASES {
                let Some(evict_base) = self
                    .dismissed
                    .iter()
                    .min_by_key(|(_, (seq, _))| *seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.dismissed.remove(&evict_base);
            }
        }
        self.dismissed_seq = self.dismissed_seq.wrapping_add(1);
        let seq = self.dismissed_seq;
        let entry = self.dismissed.entry(base).or_default();
        entry.0 = seq;
        &mut entry.1
    }
}

#[derive(Default)]
pub(super) struct GitignoreStateStore {
    next_seq: u64,
    pub(super) entries: HashMap<OwnerWorkspaceKey, OwnerGitignoreState>,
}

impl GitignoreStateStore {
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    pub(super) fn get_or_insert_mut(&mut self, key: OwnerWorkspaceKey) -> &mut OwnerGitignoreState {
        if !self.entries.contains_key(&key) {
            // Evict-only retention bound reusing `GITIGNORE_REGISTRY_MAX_BASES`.
            while self.entries.len() >= GITIGNORE_REGISTRY_MAX_BASES {
                let Some(evict_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, state)| state.last_used_seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&evict_key);
            }
        }
        let seq = self.alloc_seq();
        let entry = self.entries.entry(key).or_default();
        entry.last_used_seq = seq;
        entry
    }

    pub(super) fn get_mut(&mut self, key: &OwnerWorkspaceKey) -> Option<&mut OwnerGitignoreState> {
        let seq = self.next_seq.wrapping_add(1);
        let entry = self.entries.get_mut(key)?;
        self.next_seq = seq;
        entry.last_used_seq = seq;
        Some(entry)
    }
}

/// Instance-scoped gitignore suggestion/dismissal registry keyed by
/// `(tenant_id, owner_id)`.
#[derive(Clone, Default)]
pub(crate) struct GitignoreStates {
    inner: Arc<Mutex<GitignoreStateStore>>,
}

impl GitignoreStates {
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, GitignoreStateStore> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}
