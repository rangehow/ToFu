//! Storage abstraction seam (`KvRead`, `KvWrite`) and in-memory COW-branchable `MemKv`.
//!
//! # Responsibility
//!
//! Decouples all search indices in `tofu-harness-index` from any concrete storage engine.
//! Any ordered key-value store (such as a transactional COW B+Tree write transaction or
//! read snapshot) can host BM25 and HNSW indices simply by implementing [`KvRead`] and
//! [`KvWrite`].
//!
//! # Invariants
//!
//! - `scan_prefix(prefix)` MUST return all entries whose keys start with `prefix`, sorted
//!   in ascending lexicographical byte order.
//! - `MemKv` wraps `Arc<BTreeMap<Vec<u8>, Vec<u8>>>`: [`Clone`] / [`MemKv::fork`] is O(1)
//!   reference-count increment with copy-on-write mutation via `Arc::make_mut`, providing
//!   exact branch-isolation semantics for standalone tests, examples, and benchmarks.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use crate::IndexError;

/// Key-value pair returned by ordered prefix scans.
pub type KvEntry = (Vec<u8>, Vec<u8>);

/// Visitor invoked per streamed entry by [`KvRead::scan_prefix_each`].
pub type KvScanVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<(), IndexError>;

/// Visitor invoked with a borrowed value slice by [`KvRead::get_with`].
pub type KvValueVisitor<'a> = &'a mut dyn FnMut(&[u8]) -> Result<(), IndexError>;

/// Read-only ordered key-value view (e.g., an MVCC snapshot or read transaction).
pub trait KvRead {
    /// Retrieves the value associated with `key`, or `None` if absent.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError>;

    /// Invokes `f` with a borrowed slice of the value associated with `key` if present,
    /// returning `Ok(true)` if the key existed and `Ok(false)` otherwise.
    ///
    /// The default implementation delegates to [`KvRead::get`], keeping all existing
    /// implementors source-compatible while allowing in-memory or zero-copy backends
    /// to eliminate per-lookup `Vec<u8>` clones on hot paths.
    fn get_with(&self, key: &[u8], f: KvValueVisitor<'_>) -> Result<bool, IndexError> {
        match self.get(key)? {
            Some(bytes) => {
                f(&bytes)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Scans all key-value pairs whose key begins with `prefix`, ordered lexicographically by key.
    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError>;

    /// Streams every key-value pair whose key begins with `prefix`, in the
    /// same lexicographic order as [`KvRead::scan_prefix`], invoking `f`
    /// per entry without materializing the whole scan. The default
    /// implementation delegates to `scan_prefix`, so existing implementors
    /// keep compiling unchanged; backends with cursor iteration override it
    /// to avoid a full-corpus clone during snapshot loads.
    fn scan_prefix_each(&self, prefix: &[u8], f: KvScanVisitor<'_>) -> Result<(), IndexError> {
        for (key, value) in self.scan_prefix(prefix)? {
            f(&key, &value)?;
        }
        Ok(())
    }
}

/// Read-write ordered key-value view (e.g., an ACID write transaction).
pub trait KvWrite: KvRead {
    /// Inserts or overwrites `key` with `value`.
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError>;

    /// Deletes `key` if present (idempotent no-op if absent).
    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError>;
}

impl<T: KvRead + ?Sized> KvRead for &T {
    #[inline]
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        (**self).get(key)
    }

    #[inline]
    fn get_with(&self, key: &[u8], f: KvValueVisitor<'_>) -> Result<bool, IndexError> {
        (**self).get_with(key, f)
    }

    #[inline]
    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        (**self).scan_prefix(prefix)
    }

    #[inline]
    fn scan_prefix_each(&self, prefix: &[u8], f: KvScanVisitor<'_>) -> Result<(), IndexError> {
        (**self).scan_prefix_each(prefix, f)
    }
}

impl<T: KvRead + ?Sized> KvRead for &mut T {
    #[inline]
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        (**self).get(key)
    }

    #[inline]
    fn get_with(&self, key: &[u8], f: KvValueVisitor<'_>) -> Result<bool, IndexError> {
        (**self).get_with(key, f)
    }

    #[inline]
    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        (**self).scan_prefix(prefix)
    }

    #[inline]
    fn scan_prefix_each(&self, prefix: &[u8], f: KvScanVisitor<'_>) -> Result<(), IndexError> {
        (**self).scan_prefix_each(prefix, f)
    }
}

impl<T: KvWrite + ?Sized> KvWrite for &mut T {
    #[inline]
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError> {
        (**self).put(key, value)
    }

    #[inline]
    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError> {
        (**self).delete(key)
    }
}

/// Ordered in-memory KV store backed by `Arc<BTreeMap<Vec<u8>, Vec<u8>>>`.
///
/// Cloning or calling [`MemKv::fork`] shares the underlying map in O(1) time and isolates
/// subsequent writes via copy-on-write, mirroring COW B+Tree branching semantics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemKv {
    inner: Arc<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl MemKv {
    /// Creates an empty in-memory KV store.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BTreeMap::new()),
        }
    }

    /// Creates an isolated branch sharing the current snapshot in O(1).
    #[inline]
    pub fn fork(&self) -> Self {
        self.clone()
    }

    /// Returns the total number of live key-value entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the store contains no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Counts entries whose key begins with `prefix`.
    pub fn count_prefix(&self, prefix: &[u8]) -> usize {
        self.inner
            .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .count()
    }

    /// Sums the total value byte length of all entries whose key begins with `prefix`.
    pub fn value_bytes_for_prefix(&self, prefix: &[u8]) -> usize {
        self.inner
            .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(_, v)| v.len())
            .sum()
    }

    /// Sums the total key + value byte length of all entries whose key begins with `prefix`.
    pub fn total_bytes_for_prefix(&self, prefix: &[u8]) -> usize {
        self.inner
            .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| k.len() + v.len())
            .sum()
    }

    /// Computes a deterministic 32-byte BLAKE3 cryptographic fingerprint of the entire KV snapshot.
    ///
    /// Mirrors a COW B+Tree root `BlockId`: forked snapshots share an identical fingerprint until
    /// mutated, and any key/value insert, update, or delete produces a distinct fingerprint.
    pub fn root_fingerprint(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&(self.inner.len() as u64).to_le_bytes());
        for (k, v) in self.inner.iter() {
            hasher.update(&(k.len() as u64).to_le_bytes());
            hasher.update(k);
            hasher.update(&(v.len() as u64).to_le_bytes());
            hasher.update(v);
        }
        *hasher.finalize().as_bytes()
    }

    /// Borrows the underlying ordered `BTreeMap`.
    #[inline]
    pub fn as_btree(&self) -> &BTreeMap<Vec<u8>, Vec<u8>> {
        &self.inner
    }
}

impl KvRead for MemKv {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        Ok(self.inner.get(key).cloned())
    }

    fn get_with(&self, key: &[u8], f: KvValueVisitor<'_>) -> Result<bool, IndexError> {
        match self.inner.get(key) {
            Some(v) => {
                f(v)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        let mut out = Vec::new();
        for (k, v) in self
            .inner
            .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
        {
            if !k.starts_with(prefix) {
                break;
            }
            out.push((k.clone(), v.clone()));
        }
        Ok(out)
    }

    fn scan_prefix_each(&self, prefix: &[u8], f: KvScanVisitor<'_>) -> Result<(), IndexError> {
        for (k, v) in self
            .inner
            .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
        {
            if !k.starts_with(prefix) {
                break;
            }
            f(k, v)?;
        }
        Ok(())
    }
}

impl KvWrite for MemKv {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError> {
        Arc::make_mut(&mut self.inner).insert(key, value);
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError> {
        Arc::make_mut(&mut self.inner).remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_kv_put_get_delete_and_prefix_scan() {
        let mut kv = MemKv::new();
        kv.put(b"a/1".to_vec(), b"one".to_vec()).unwrap();
        kv.put(b"a/2".to_vec(), b"two".to_vec()).unwrap();
        kv.put(b"b/1".to_vec(), b"three".to_vec()).unwrap();

        assert_eq!(kv.get(b"a/1").unwrap(), Some(b"one".to_vec()));
        assert_eq!(kv.get(b"missing").unwrap(), None);

        let scanned = kv.scan_prefix(b"a/").unwrap();
        assert_eq!(
            scanned,
            vec![
                (b"a/1".to_vec(), b"one".to_vec()),
                (b"a/2".to_vec(), b"two".to_vec()),
            ]
        );

        kv.delete(b"a/1").unwrap();
        assert_eq!(kv.get(b"a/1").unwrap(), None);
        assert_eq!(kv.len(), 2);
    }

    #[test]
    fn mem_kv_fork_isolates_mutations() {
        let mut base = MemKv::new();
        base.put(b"shared".to_vec(), b"v0".to_vec()).unwrap();

        let mut branch_a = base.fork();
        let mut branch_b = base.fork();

        branch_a.put(b"only_a".to_vec(), b"a".to_vec()).unwrap();
        branch_a.put(b"shared".to_vec(), b"va".to_vec()).unwrap();

        branch_b.put(b"only_b".to_vec(), b"b".to_vec()).unwrap();

        assert_eq!(base.get(b"shared").unwrap(), Some(b"v0".to_vec()));
        assert_eq!(base.get(b"only_a").unwrap(), None);
        assert_eq!(base.get(b"only_b").unwrap(), None);

        assert_eq!(branch_a.get(b"shared").unwrap(), Some(b"va".to_vec()));
        assert_eq!(branch_a.get(b"only_a").unwrap(), Some(b"a".to_vec()));
        assert_eq!(branch_a.get(b"only_b").unwrap(), None);

        assert_eq!(branch_b.get(b"shared").unwrap(), Some(b"v0".to_vec()));
        assert_eq!(branch_b.get(b"only_b").unwrap(), Some(b"b".to_vec()));
        assert_eq!(branch_b.get(b"only_a").unwrap(), None);
    }
}
