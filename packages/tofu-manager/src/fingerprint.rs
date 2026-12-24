//! Report the installed native manager source and executable identities,
//! and remember binary fingerprints whose file identity has not changed.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::source_identity;

pub const SUPERVISOR_VERSION: &str = "0.3.0";
pub const SUPERVISOR_PROTOCOL_VERSION: u32 = 2;
pub const BINARY_FINGERPRINTS_FILE: &str = "manager-binary-fingerprints.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_s: i64,
    mtime_ns: i64,
    ctime_s: i64,
    ctime_ns: i64,
}

impl FileIdentity {
    fn read(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
                size: metadata.size(),
                mtime_s: metadata.mtime(),
                mtime_ns: metadata.mtime_nsec(),
                ctime_s: metadata.ctime(),
                ctime_ns: metadata.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
            let (mtime_s, mtime_ns) = modified
                .map(|value| (value.as_secs() as i64, value.subsec_nanos() as i64))
                .unwrap_or_default();
            Self {
                dev: 0,
                ino: 0,
                size: metadata.len(),
                mtime_s,
                mtime_ns,
                ctime_s: 0,
                ctime_ns: 0,
            }
        }
    }

    fn matches(self, value: &Value) -> bool {
        value.get("dev").and_then(Value::as_u64) == Some(self.dev)
            && value.get("ino").and_then(Value::as_u64) == Some(self.ino)
            && value.get("size").and_then(Value::as_u64) == Some(self.size)
            && value.get("mtime_s").and_then(Value::as_i64) == Some(self.mtime_s)
            && value.get("mtime_ns").and_then(Value::as_i64) == Some(self.mtime_ns)
            && value.get("ctime_s").and_then(Value::as_i64) == Some(self.ctime_s)
            && value.get("ctime_ns").and_then(Value::as_i64) == Some(self.ctime_ns)
    }

    fn to_json(self) -> Value {
        json!({
            "dev": self.dev,
            "ino": self.ino,
            "size": self.size,
            "mtime_s": self.mtime_s,
            "mtime_ns": self.mtime_ns,
            "ctime_s": self.ctime_s,
            "ctime_ns": self.ctime_ns,
        })
    }
}

/// Exact cache of binary SHA-256 values keyed by canonical path and guarded by
/// the complete file identity (device, inode, size and both timestamps). Any
/// replacement or write changes at least the inode, size, mtime or ctime, so a
/// hit cannot return a digest for different bytes. The file is manager-owned,
/// private and rewritten atomically; it holds hashes only, never credentials.
pub struct BinaryFingerprints {
    path: PathBuf,
    entries: BTreeMap<String, Value>,
    dirty: bool,
    hits: u64,
    misses: u64,
}

impl BinaryFingerprints {
    pub fn load(path: PathBuf) -> Self {
        let entries = crate::json::read_object(&path)
            .into_iter()
            .filter(|(_, value)| value.is_object())
            .collect();
        Self {
            path,
            entries,
            dirty: false,
            hits: 0,
            misses: 0,
        }
    }

    pub fn sha256(&mut self, binary: &Path) -> Result<String, String> {
        let metadata = fs::metadata(binary)
            .map_err(|error| format!("cannot stat {}: {error}", binary.display()))?;
        let identity = FileIdentity::read(&metadata);
        let key = crate::win32::canonical_path(binary)
            .to_string_lossy()
            .into_owned();
        if let Some(entry) = self.entries.get(&key) {
            if identity.matches(entry) {
                if let Some(value) = entry.get("sha256").and_then(Value::as_str) {
                    self.hits += 1;
                    crate::mlog!(Info, "binary fingerprint {} (cached)", binary.display());
                    return Ok(value.to_owned());
                }
            }
        }
        // Hardlinks (such as `tofu-engine` -> `tofu-server`) and `/proc/<pid>/exe`
        // aliases share the exact same kernel inode, size, mtime, and ctime.
        // Matching all seven identity fields reuses the verified digest safely
        // without re-reading ~180 MiB binaries.
        if identity.ino > 0 {
            if let Some(value) = self.entries.values().find_map(|entry| {
                identity
                    .matches(entry)
                    .then(|| entry.get("sha256").and_then(Value::as_str))
                    .flatten()
                    .map(str::to_owned)
            }) {
                let mut record = identity.to_json();
                if let Value::Object(map) = &mut record {
                    map.insert("sha256".to_owned(), Value::String(value.clone()));
                }
                self.entries.insert(key, record);
                self.dirty = true;
                self.hits += 1;
                crate::mlog!(
                    Info,
                    "binary fingerprint {} (cached via inode)",
                    binary.display()
                );
                return Ok(value);
            }
        }
        let value = crate::certification::sha256_file(binary)
            .map_err(|error| format!("cannot fingerprint {}: {error}", binary.display()))?;
        let mut record = identity.to_json();
        if let Value::Object(map) = &mut record {
            map.insert("sha256".to_owned(), Value::String(value.clone()));
        }
        self.entries.insert(key, record);
        self.dirty = true;
        self.misses += 1;
        crate::mlog!(Info, "binary fingerprint {} (hashed)", binary.display());
        Ok(value)
    }

    pub fn flush(&mut self) -> Result<(), String> {
        if !self.dirty {
            return Ok(());
        }
        let mut entries = serde_json::Map::new();
        entries.extend(self.entries.clone());
        crate::json::write_private_atomic(&self.path, &Value::Object(entries))
            .map_err(|error| format!("cannot write {}: {error}", self.path.display()))?;
        self.dirty = false;
        Ok(())
    }

    #[cfg(test)]
    fn counts(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }
}

/// Fingerprint one manager-owned binary through the project's shared cache.
pub fn cached_binary_sha256(project: &Path, binary: &Path) -> Result<String, String> {
    let path = project.join("data").join(BINARY_FINGERPRINTS_FILE);
    let mut fingerprints = BinaryFingerprints::load(path);
    let value = fingerprints.sha256(binary)?;
    fingerprints.flush()?;
    Ok(value)
}

pub fn installed_source_fingerprint() -> &'static str {
    env!("TOFU_MANAGER_SOURCE_FINGERPRINT")
}

pub fn checkout_source_fingerprint(project: &Path) -> std::io::Result<Option<String>> {
    if !source_identity::has_checkout(project) {
        return Ok(None);
    }
    let paths = source_identity::inputs(project)?;
    source_identity::fingerprint(project, &paths).map(Some)
}

#[derive(Clone, Debug)]
struct CachedCheckoutFingerprint {
    dirs: Vec<(PathBuf, FileIdentity)>,
    files: Vec<(PathBuf, FileIdentity)>,
    fingerprint: Option<String>,
}

fn checkout_fingerprint_cache() -> &'static Mutex<HashMap<PathBuf, CachedCheckoutFingerprint>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedCheckoutFingerprint>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn collect_source_dirs(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    out.push(rel.to_path_buf());
    for entry in fs::read_dir(root.join(rel))? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            collect_source_dirs(root, &rel.join(entry.file_name()), out)?;
        }
    }
    Ok(())
}

fn witness_matches(project: &Path, entries: &[(PathBuf, FileIdentity)]) -> bool {
    entries.iter().all(|(rel, expected)| {
        fs::metadata(project.join(rel))
            .map(|meta| FileIdentity::read(&meta) == *expected)
            .unwrap_or(false)
    })
}

/// Refresh the cached checkout source fingerprint for `project` using exact
/// `(dev, ino, size, mtime, ctime)` witnesses across every source input file
/// and `packages/tofu-manager/src` subdirectory.
///
/// Unchanged checkouts avoid reading or hashing any source bytes (no arbitrary
/// TTL). Transient I/O errors return `None` without poisoning the cache.
pub fn refresh_checkout_source_fingerprint(project: &Path) -> Option<String> {
    let key = crate::win32::canonical_path(project);
    let cached = checkout_fingerprint_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned();
    if let Some(entry) = cached {
        let valid = match entry.fingerprint {
            None => !source_identity::has_checkout(&key),
            Some(_) => witness_matches(&key, &entry.dirs) && witness_matches(&key, &entry.files),
        };
        if valid {
            return entry.fingerprint;
        }
    }
    if !source_identity::has_checkout(&key) {
        checkout_fingerprint_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key,
                CachedCheckoutFingerprint {
                    dirs: Vec::new(),
                    files: Vec::new(),
                    fingerprint: None,
                },
            );
        return None;
    }
    let mut dirs = Vec::new();
    let src_rel = Path::new("packages/tofu-manager/src");
    if key.join(src_rel).is_dir() && collect_source_dirs(&key, src_rel, &mut dirs).is_err() {
        return None;
    }
    dirs.sort_unstable();
    let paths = source_identity::inputs(&key).ok()?;
    // Record witnesses before hashing so a concurrent edit cannot cache a stale digest.
    let mut dir_ids = Vec::with_capacity(dirs.len());
    for rel in dirs {
        let meta = fs::metadata(key.join(&rel)).ok()?;
        dir_ids.push((rel, FileIdentity::read(&meta)));
    }
    let mut file_ids = Vec::with_capacity(paths.len());
    for rel in &paths {
        let meta = fs::metadata(key.join(rel)).ok()?;
        file_ids.push((rel.clone(), FileIdentity::read(&meta)));
    }
    let digest = source_identity::fingerprint(&key, &paths).ok()?;
    checkout_fingerprint_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(
            key,
            CachedCheckoutFingerprint {
                dirs: dir_ids,
                files: file_ids,
                fingerprint: Some(digest.clone()),
            },
        );
    Some(digest)
}

/// Return the last cached checkout source fingerprint for `project` without
/// walking the filesystem on every `/health` request. Populates once on first
/// lookup when `reconcile` / `Server::new` has not seeded it yet.
pub fn cached_checkout_source_fingerprint(project: &Path) -> Option<String> {
    let key = crate::win32::canonical_path(project);
    if let Some(entry) = checkout_fingerprint_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()
    {
        return entry.fingerprint;
    }
    refresh_checkout_source_fingerprint(&key)
}

pub fn supervisor_source_fingerprint(project: &Path) -> String {
    match checkout_source_fingerprint(project) {
        Ok(Some(digest)) => digest,
        Ok(None) => installed_source_fingerprint().to_owned(),
        Err(_) => String::new(),
    }
}

pub fn binary_sha256() -> String {
    crate::certification::sha256_file(Path::new("/proc/self/exe")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_identity_matches_the_native_checkout_and_changes_with_source() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(
            checkout_source_fingerprint(&repo).unwrap().unwrap(),
            installed_source_fingerprint()
        );
        let scratch = std::env::temp_dir().join(format!(
            "tofu-manager-native-source-test-{}",
            std::process::id()
        ));
        let paths = source_identity::inputs(&repo).unwrap();
        for path in paths {
            let destination = scratch.join(&path);
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
            std::fs::copy(repo.join(path), destination).unwrap();
        }
        let original = supervisor_source_fingerprint(&scratch);
        let source = scratch.join("packages/tofu-manager/src/lib.rs");
        std::fs::write(source, b"changed native manager implementation").unwrap();
        assert_ne!(original, supervisor_source_fingerprint(&scratch));
        std::fs::remove_dir_all(scratch).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("tofu-manager-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn binary_fingerprints_reuse_unchanged_files_and_rehash_changed_ones() {
        let root = scratch("binary-fingerprints");
        let binary = root.join("bin");
        std::fs::write(&binary, b"first").unwrap();
        let cache_path = root.join("cache.json");
        let mut cache = BinaryFingerprints::load(cache_path.clone());
        let first = cache.sha256(&binary).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.counts(), (0, 1));

        let mut cache = BinaryFingerprints::load(cache_path.clone());
        assert_eq!(cache.sha256(&binary).unwrap(), first);
        assert_eq!(cache.counts(), (1, 0));

        std::fs::write(&binary, b"second version").unwrap();
        let mut cache = BinaryFingerprints::load(cache_path);
        let second = cache.sha256(&binary).unwrap();
        assert_ne!(second, first);
        assert_eq!(cache.counts(), (0, 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn binary_fingerprints_reuse_hash_across_hardlinks_and_rehash_when_unlinked() {
        let root = scratch("binary-fingerprints-hardlink");
        let server = root.join("tofu-server");
        let engine = root.join("tofu-engine");
        std::fs::write(&server, b"multicall payload").unwrap();
        std::fs::hard_link(&server, &engine).unwrap();
        let cache_path = root.join("cache.json");

        let mut cache = BinaryFingerprints::load(cache_path.clone());
        let server_sha = cache.sha256(&server).unwrap();
        let engine_sha = cache.sha256(&engine).unwrap();
        assert_eq!(server_sha, engine_sha);
        assert_eq!(cache.counts(), (1, 1));
        cache.flush().unwrap();

        // Replacing the hardlink target with a distinct file invalidates its inode match.
        std::fs::remove_file(&engine).unwrap();
        std::fs::write(&engine, b"standalone engine").unwrap();
        let mut cache = BinaryFingerprints::load(cache_path);
        let replaced_sha = cache.sha256(&engine).unwrap();
        assert_ne!(replaced_sha, server_sha);
        assert_eq!(cache.counts(), (0, 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_binary_fingerprint_cache_falls_back_to_hashing() {
        let root = scratch("binary-fingerprints-corrupt");
        let binary = root.join("bin");
        std::fs::write(&binary, b"payload").unwrap();
        let cache_path = root.join("data").join(BINARY_FINGERPRINTS_FILE);
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        std::fs::write(&cache_path, b"not json").unwrap();

        let value = cached_binary_sha256(&root, &binary).unwrap();
        assert_eq!(value.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut cache = BinaryFingerprints::load(cache_path);
        assert_eq!(cache.sha256(&binary).unwrap(), value);
        assert_eq!(cache.counts(), (1, 0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_checkout_source_fingerprint_serves_cache_and_refreshes_on_edit() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scratch = scratch("cached-checkout-fp");
        for path in source_identity::inputs(&repo).unwrap() {
            let destination = scratch.join(&path);
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
            std::fs::copy(repo.join(&path), destination).unwrap();
        }
        let initial = refresh_checkout_source_fingerprint(&scratch).unwrap();
        assert_eq!(
            cached_checkout_source_fingerprint(&scratch),
            Some(initial.clone())
        );

        std::fs::write(
            scratch.join("packages/tofu-manager/src/lib.rs"),
            b"modified manager source for witness invalidation\n",
        )
        .unwrap();
        // `cached_checkout_source_fingerprint` avoids walking disk on `/health` until refresh runs.
        assert_eq!(
            cached_checkout_source_fingerprint(&scratch),
            Some(initial.clone())
        );
        let refreshed = refresh_checkout_source_fingerprint(&scratch).unwrap();
        assert_ne!(refreshed, initial);
        assert_eq!(
            cached_checkout_source_fingerprint(&scratch),
            Some(refreshed)
        );
        std::fs::remove_dir_all(scratch).unwrap();
    }
}
