#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/pinned_import_source.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{
    abspath_lexical, map_io_error, opt_bool, opt_str, opt_str_vec, req_f64, req_i64, req_str,
    req_str_vec, req_u64,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub const SNAPSHOT_FORMAT: &str = "tofu.execution-source-snapshot/v1";
const PACKAGE_INIT: &str = "__init__.py";

#[derive(Debug, Clone)]
struct PinEntry {
    mtime: f64,
    mtime_ns: i64,
    size: u64,
    compressed: Vec<u8>,
}

impl PinEntry {
    fn decompress(&self) -> RpcResult<Vec<u8>> {
        let mut decoder = ZlibDecoder::new(self.compressed.as_slice());
        let mut out = Vec::with_capacity(self.size as usize);
        decoder
            .read_to_end(&mut out)
            .map_err(|e| RpcError::value_error(format!("zlib decompress failed: {e}")))?;
        Ok(out)
    }

    fn on_disk(&self, path: &str) -> bool {
        match fs::metadata(path) {
            Ok(meta) => {
                let (_, mtime_ns, size) = stat_triple(&meta);
                mtime_ns == self.mtime_ns && size == self.size
            }
            Err(_) => false,
        }
    }
}

#[derive(Debug, Default)]
struct PinStore {
    roots: BTreeSet<String>,
    pins: BTreeMap<String, PinEntry>,
    packages: BTreeSet<String>,
    frozen: bool,
    frozen_sources: BTreeSet<String>,
}

#[derive(Debug, Default)]
pub struct PinnedImportState {
    next_id: u64,
    stores: HashMap<u64, PinStore>,
}

impl PinnedImportState {
    fn create(&mut self, roots: Vec<String>) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let mut store = PinStore::default();
        for r in roots {
            store.roots.insert(abspath_lexical(&r, None));
        }
        self.stores.insert(id, store);
        id
    }

    fn store_mut(&mut self, id: u64) -> RpcResult<&mut PinStore> {
        self.stores
            .get_mut(&id)
            .ok_or_else(|| RpcError::key_error(format!("unknown pin store id: {id}")))
    }

    fn store(&self, id: u64) -> RpcResult<&PinStore> {
        self.stores
            .get(&id)
            .ok_or_else(|| RpcError::key_error(format!("unknown pin store id: {id}")))
    }
}

fn stat_triple(meta: &fs::Metadata) -> (f64, i64, u64) {
    #[cfg(unix)]
    {
        let sec = meta.mtime();
        let nsec = meta.mtime_nsec();
        let mtime_ns = sec.saturating_mul(1_000_000_000).saturating_add(nsec);
        let mtime = (sec as f64) + (nsec as f64) * 1e-9;
        (mtime, mtime_ns, meta.size())
    }
    #[cfg(not(unix))]
    {
        let dur = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default();
        let mtime_ns = dur.as_nanos() as i64;
        let mtime = dur.as_secs_f64();
        (mtime, mtime_ns, meta.len())
    }
}

fn is_py_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_alphabetic()) {
        return false;
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

fn read_pin_entry(path: &str) -> Option<PinEntry> {
    let mut handle = File::open(path).ok()?;
    let before = stat_triple(&handle.metadata().ok()?);
    let mut source = Vec::new();
    handle.read_to_end(&mut source).ok()?;
    let after = stat_triple(&handle.metadata().ok()?);
    if (before.1, before.2) != (after.1, after.2) || (source.len() as u64) != after.2 {
        return None;
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&source).ok()?;
    let compressed = encoder.finish().ok()?;
    Some(PinEntry {
        mtime: after.0,
        mtime_ns: after.1,
        size: after.2,
        compressed,
    })
}

fn classify_dir_names(
    current: &str,
    root: &str,
    names: &HashSet<String>,
    recurse: bool,
    skip_packages: &HashSet<String>,
    extension_suffixes: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut sources = Vec::new();
    let mut subdirs = Vec::new();
    let mut sorted_names: Vec<&String> = names.iter().collect();
    sorted_names.sort();
    for name in sorted_names {
        if let Some(stem) = name.strip_suffix(".py") {
            if is_py_identifier(stem)
                && !extension_suffixes
                    .iter()
                    .any(|ext| names.contains(&format!("{stem}{ext}")))
            {
                sources.push(Path::new(current).join(name).to_string_lossy().into_owned());
            }
        } else if recurse
            && is_py_identifier(name)
            && name != "__pycache__"
            && !(current == root && skip_packages.contains(name.as_str()))
        {
            let child = Path::new(current).join(name);
            if child.join(PACKAGE_INIT).is_file() {
                subdirs.push(child.to_string_lossy().into_owned());
            }
        }
    }
    (sources, subdirs)
}

fn importable_sources(
    directory: &str,
    recurse: bool,
    ignore_errors: bool,
    skip_packages: &HashSet<String>,
    extension_suffixes: &[String],
) -> RpcResult<Vec<String>> {
    let mut out = Vec::new();
    let mut pending = vec![directory.to_string()];
    while let Some(current) = pending.pop() {
        let read_dir = match fs::read_dir(&current) {
            Ok(rd) => rd,
            Err(e) => {
                if !ignore_errors {
                    return Err(map_io_error(&e, &format!("scandir {current}")));
                }
                continue;
            }
        };
        let mut names = HashSet::new();
        for entry in read_dir {
            match entry {
                Ok(ent) => {
                    if let Some(s) = ent.file_name().to_str() {
                        names.insert(s.to_string());
                    }
                }
                Err(e) => {
                    if !ignore_errors {
                        return Err(map_io_error(&e, &format!("scandir entry {current}")));
                    }
                }
            }
        }
        let (sources, subdirs) = classify_dir_names(
            &current,
            directory,
            &names,
            recurse,
            skip_packages,
            extension_suffixes,
        );
        out.extend(sources);
        pending.extend(subdirs);
    }
    Ok(out)
}

fn compute_source_identity<'a, I>(sources: I) -> Value
where
    I: IntoIterator<Item = (&'a str, &'a [u8])>,
{
    let mut hasher = Sha256::new();
    let mut count: u64 = 0;
    for (path, content) in sources {
        let name = path.as_bytes();
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name);
        hasher.update((content.len() as u64).to_le_bytes());
        hasher.update(content);
        count += 1;
    }
    json!({
        "sourceSha256": hex::encode(hasher.finalize()),
        "sourceFiles": count,
    })
}

fn compute_store_identity(store: &PinStore) -> RpcResult<Value> {
    let mut hasher = Sha256::new();
    let mut count: u64 = 0;
    for (path, pin) in &store.pins {
        let content = pin.decompress()?;
        let name = path.as_bytes();
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name);
        hasher.update((content.len() as u64).to_le_bytes());
        hasher.update(&content);
        count += 1;
    }
    Ok(json!({
        "sourceSha256": hex::encode(hasher.finalize()),
        "sourceFiles": count,
    }))
}

fn list_application_sources(
    roots: &BTreeSet<String>,
    extension_suffixes: &[String],
    skip_packages: &HashSet<String>,
) -> RpcResult<BTreeSet<String>> {
    let mut all = BTreeSet::new();
    for root in roots {
        let found = importable_sources(root, true, false, skip_packages, extension_suffixes)?;
        for p in found {
            all.insert(abspath_lexical(&p, None));
        }
    }
    Ok(all)
}

fn record_packages_for_sources(store: &mut PinStore, sources: &BTreeSet<String>) {
    for path in sources {
        let p = Path::new(path);
        for root in &store.roots {
            if let Ok(rel) = p.strip_prefix(Path::new(root)) {
                let mut comps = rel.components();
                if let (Some(first), Some(_second)) = (comps.next(), comps.next()) {
                    if let Some(name) = first.as_os_str().to_str() {
                        if name != ".." {
                            store.packages.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }
}

pub fn dispatch(state: &mut PinnedImportState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.pinned_import.importable_sources" => {
            let directory = req_str(payload, "directory")?;
            let recurse = opt_bool(payload, "recurse", false);
            let ignore_errors = opt_bool(payload, "ignore_errors", true);
            let skip_packages: HashSet<String> =
                opt_str_vec(payload, "skip_packages").into_iter().collect();
            let extension_suffixes = opt_str_vec(payload, "extension_suffixes");
            let found = importable_sources(
                directory,
                recurse,
                ignore_errors,
                &skip_packages,
                &extension_suffixes,
            )?;
            Ok(json!(found))
        }
        "runtime.pinned_import.classify_dir_entries" => {
            let current = req_str(payload, "current")?;
            let root = req_str(payload, "root")?;
            let names: HashSet<String> = req_str_vec(payload, "names")?.into_iter().collect();
            let recurse = opt_bool(payload, "recurse", false);
            let skip_packages: HashSet<String> =
                opt_str_vec(payload, "skip_packages").into_iter().collect();
            let extension_suffixes = opt_str_vec(payload, "extension_suffixes");
            let (sources, subdirs) = classify_dir_names(
                current,
                root,
                &names,
                recurse,
                &skip_packages,
                &extension_suffixes,
            );
            Ok(json!({ "sources": sources, "subdirs": subdirs }))
        }
        "runtime.pinned_import.source_identity" => {
            let items = payload
                .get("sources")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("missing 'sources' array"))?;
            let mut decoded: Vec<(String, Vec<u8>)> = Vec::with_capacity(items.len());
            for pair in items {
                let arr = pair
                    .as_array()
                    .filter(|a| a.len() == 2)
                    .ok_or_else(|| RpcError::value_error("source entry must be [path, b64]"))?;
                let path = arr[0]
                    .as_str()
                    .ok_or_else(|| RpcError::value_error("source path must be str"))?;
                let b64 = arr[1]
                    .as_str()
                    .ok_or_else(|| RpcError::value_error("source content must be base64 str"))?;
                let bytes = BASE64
                    .decode(b64)
                    .map_err(|e| RpcError::value_error(format!("invalid base64: {e}")))?;
                decoded.push((path.to_string(), bytes));
            }
            let identity =
                compute_source_identity(decoded.iter().map(|(p, b)| (p.as_str(), b.as_slice())));
            Ok(identity)
        }
        "runtime.pinned_import.create_store" => {
            let roots = req_str_vec(payload, "roots")?;
            let id = state.create(roots);
            Ok(json!({ "id": id }))
        }
        "runtime.pinned_import.drop_store" => {
            let id = req_u64(payload, "id")?;
            state.stores.remove(&id);
            Ok(Value::Null)
        }
        "runtime.pinned_import.read_pin" => {
            let path = req_str(payload, "path")?;
            match read_pin_entry(path) {
                None => Ok(Value::Null),
                Some(entry) => Ok(json!({
                    "mtime": entry.mtime,
                    "mtime_ns": entry.mtime_ns,
                    "size": entry.size,
                    "compressed_b64": BASE64.encode(&entry.compressed),
                })),
            }
        }
        "runtime.pinned_import.insert_pin" => {
            let id = req_u64(payload, "id")?;
            let path = abspath_lexical(req_str(payload, "path")?, None);
            let mtime = req_f64(payload, "mtime")?;
            let mtime_ns = req_i64(payload, "mtime_ns")?;
            let size = req_u64(payload, "size")?;
            let compressed_b64 = req_str(payload, "compressed_b64")?;
            let compressed = BASE64
                .decode(compressed_b64)
                .map_err(|e| RpcError::value_error(format!("invalid base64: {e}")))?;
            let compressed_size = compressed.len();
            let store = state.store_mut(id)?;
            if store.pins.contains_key(&path) {
                return Ok(json!({ "inserted": false }));
            }
            store.pins.insert(
                path,
                PinEntry {
                    mtime,
                    mtime_ns,
                    size,
                    compressed,
                },
            );
            Ok(json!({
                "inserted": true,
                "size": size,
                "compressed_size": compressed_size,
            }))
        }
        "runtime.pinned_import.adopt_package" => {
            let id = req_u64(payload, "id")?;
            let name = req_str(payload, "name")?.to_string();
            let store = state.store_mut(id)?;
            let adopted = store.packages.insert(name);
            Ok(json!({ "adopted": adopted }))
        }
        "runtime.pinned_import.has_package" => {
            let id = req_u64(payload, "id")?;
            let name = req_str(payload, "name")?;
            let store = state.store(id)?;
            Ok(Value::Bool(store.packages.contains(name)))
        }
        "runtime.pinned_import.packages" => {
            let id = req_u64(payload, "id")?;
            let store = state.store(id)?;
            let pkgs: Vec<&String> = store.packages.iter().collect();
            Ok(json!(pkgs))
        }
        "runtime.pinned_import.sweep" => {
            let id = req_u64(payload, "id")?;
            let roots = opt_str_vec(payload, "roots");
            let packages = opt_str_vec(payload, "packages");
            let extension_suffixes = opt_str_vec(payload, "extension_suffixes");
            let empty_skip = HashSet::new();
            let mut candidates = Vec::new();
            for root in &roots {
                candidates.extend(importable_sources(
                    root,
                    false,
                    true,
                    &empty_skip,
                    &extension_suffixes,
                )?);
            }
            for pkg in &packages {
                candidates.extend(importable_sources(
                    pkg,
                    true,
                    true,
                    &empty_skip,
                    &extension_suffixes,
                )?);
            }
            let store = state.store_mut(id)?;
            let mut pinned: u64 = 0;
            let mut unpinned: u64 = 0;
            let mut source_bytes: u64 = 0;
            let mut compressed_bytes: u64 = 0;
            for path in candidates {
                let key = abspath_lexical(&path, None);
                if store.pins.contains_key(&key) {
                    continue;
                }
                match read_pin_entry(&path) {
                    None => unpinned += 1,
                    Some(entry) => {
                        let sz = entry.size;
                        let csz = entry.compressed.len() as u64;
                        if store.pins.insert(key, entry).is_none() {
                            pinned += 1;
                            source_bytes += sz;
                            compressed_bytes += csz;
                        }
                    }
                }
            }
            Ok(json!({
                "pinned": pinned,
                "unpinned": unpinned,
                "source_bytes": source_bytes,
                "compressed_bytes": compressed_bytes,
            }))
        }
        "runtime.pinned_import.freeze" => {
            let id = req_u64(payload, "id")?;
            let extension_suffixes = opt_str_vec(payload, "extension_suffixes");
            let skip_packages: HashSet<String> =
                opt_str_vec(payload, "skip_packages").into_iter().collect();
            let store = state.store_mut(id)?;
            let sources =
                list_application_sources(&store.roots, &extension_suffixes, &skip_packages)?;
            for path in &sources {
                if !store.pins.contains_key(path) {
                    let pin = read_pin_entry(path).ok_or_else(|| {
                        RpcError::runtime_error(format!("Could not pin execution source: {path}"))
                    })?;
                    store.pins.insert(path.clone(), pin);
                }
            }
            record_packages_for_sources(store, &sources);
            store.frozen = true;
            store.frozen_sources = sources;
            compute_store_identity(store)
        }
        "runtime.pinned_import.finalize_freeze" => {
            let id = req_u64(payload, "id")?;
            let sources: BTreeSet<String> = req_str_vec(payload, "sources")?
                .into_iter()
                .map(|p| abspath_lexical(&p, None))
                .collect();
            let store = state.store_mut(id)?;
            record_packages_for_sources(store, &sources);
            store.frozen = true;
            store.frozen_sources = sources;
            compute_store_identity(store)
        }
        "runtime.pinned_import.identity" => {
            let id = req_u64(payload, "id")?;
            let store = state.store(id)?;
            compute_store_identity(store)
        }
        "runtime.pinned_import.unchanged_since_freeze" => {
            let id = req_u64(payload, "id")?;
            let extension_suffixes = opt_str_vec(payload, "extension_suffixes");
            let skip_packages: HashSet<String> =
                opt_str_vec(payload, "skip_packages").into_iter().collect();
            let store = state.store(id)?;
            if !store.frozen {
                return Ok(Value::Bool(false));
            }
            let current_sources =
                list_application_sources(&store.roots, &extension_suffixes, &skip_packages)?;
            if current_sources != store.frozen_sources {
                return Ok(Value::Bool(false));
            }
            for path in &store.frozen_sources {
                let Some(pin) = store.pins.get(path) else {
                    return Ok(Value::Bool(false));
                };
                if pin.on_disk(path) {
                    continue;
                }
                let Some(current) = read_pin_entry(path) else {
                    return Ok(Value::Bool(false));
                };
                if current.decompress()? != pin.decompress()? {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        }
        "runtime.pinned_import.lookup_pin" => {
            let id = req_u64(payload, "id")?;
            let store = state.store(id)?;
            if let Some(candidates) = payload.get("candidates").and_then(Value::as_array) {
                for (index, item) in candidates.iter().enumerate() {
                    if let Some(raw_path) = item.as_str() {
                        let key = abspath_lexical(raw_path, None);
                        if let Some(pin) = store.pins.get(&key) {
                            return Ok(json!({
                                "index": index,
                                "key": key,
                                "mtime": pin.mtime,
                                "mtime_ns": pin.mtime_ns,
                                "size": pin.size,
                            }));
                        }
                    }
                }
                return Ok(Value::Null);
            }
            let raw_path = req_str(payload, "path")?;
            let key = abspath_lexical(raw_path, None);
            match store.pins.get(&key) {
                None => Ok(Value::Null),
                Some(pin) => Ok(json!({
                    "key": key,
                    "mtime": pin.mtime,
                    "mtime_ns": pin.mtime_ns,
                    "size": pin.size,
                })),
            }
        }
        "runtime.pinned_import.lookup_spec" => {
            let id = req_u64(payload, "id")?;
            let fullname = req_str(payload, "fullname")?;
            let entries = opt_str_vec(payload, "entries");
            let cwd = opt_str(payload, "cwd");
            let filter_to_roots = opt_bool(payload, "filter_to_roots", false);
            let store = state.store(id)?;
            let tail = fullname.rsplit('.').next().unwrap_or(fullname);
            for entry in entries {
                let probe = if entry.is_empty() {
                    "."
                } else {
                    entry.as_str()
                };
                let directory = abspath_lexical(probe, cwd);
                if filter_to_roots && !store.roots.contains(&directory) {
                    continue;
                }
                let location = Path::new(&directory).join(tail);
                let location_str = location.to_string_lossy().into_owned();
                let pkg_init = location.join(PACKAGE_INIT).to_string_lossy().into_owned();
                if let Some(pin) = store.pins.get(&pkg_init) {
                    return Ok(json!({
                        "origin": pkg_init,
                        "locations": [location_str],
                        "mtime": pin.mtime,
                        "mtime_ns": pin.mtime_ns,
                        "size": pin.size,
                    }));
                }
                let mod_py = format!("{location_str}.py");
                if let Some(pin) = store.pins.get(&mod_py) {
                    return Ok(json!({
                        "origin": mod_py,
                        "locations": Value::Null,
                        "mtime": pin.mtime,
                        "mtime_ns": pin.mtime_ns,
                        "size": pin.size,
                    }));
                }
            }
            Ok(Value::Null)
        }
        "runtime.pinned_import.pin_paths" => {
            let id = req_u64(payload, "id")?;
            let store = state.store(id)?;
            let paths: Vec<&String> = store.pins.keys().collect();
            Ok(json!(paths))
        }
        "runtime.pinned_import.pin_source" => {
            let id = req_u64(payload, "id")?;
            let key = abspath_lexical(req_str(payload, "path")?, None);
            let store = state.store(id)?;
            let pin = store
                .pins
                .get(&key)
                .ok_or_else(|| RpcError::key_error(format!("pin not found: {key}")))?;
            let bytes = pin.decompress()?;
            Ok(json!({ "source_b64": BASE64.encode(&bytes) }))
        }
        "runtime.pinned_import.pin_on_disk" => {
            let id = req_u64(payload, "id")?;
            let path = req_str(payload, "path")?;
            let key = abspath_lexical(path, None);
            let store = state.store(id)?;
            let on_disk = store
                .pins
                .get(&key)
                .map(|p| p.on_disk(path))
                .unwrap_or(false);
            Ok(Value::Bool(on_disk))
        }
        "runtime.pinned_import.export_snapshot" => {
            let id = req_u64(payload, "id")?;
            let loaded = opt_str_vec(payload, "loaded");
            let store = state.store(id)?;
            if !store.frozen {
                return Err(RpcError::runtime_error(
                    "Only a frozen execution generation can be exported",
                ));
            }
            let mut pins_map = Map::new();
            for (path, pin) in &store.pins {
                pins_map.insert(
                    path.clone(),
                    json!([
                        pin.mtime,
                        pin.mtime_ns,
                        pin.size,
                        BASE64.encode(&pin.compressed)
                    ]),
                );
            }
            let roots: Vec<&String> = store.roots.iter().collect();
            let packages: Vec<&String> = store.packages.iter().collect();
            Ok(json!({
                "format": SNAPSHOT_FORMAT,
                "roots": roots,
                "packages": packages,
                "pins": Value::Object(pins_map),
                "loaded": loaded,
            }))
        }
        "runtime.pinned_import.restore_snapshot" => {
            let fmt = opt_str(payload, "format").unwrap_or("");
            if fmt != SNAPSHOT_FORMAT {
                return Err(RpcError::runtime_error("Not an execution source snapshot"));
            }
            let roots = req_str_vec(payload, "roots")?;
            let packages = req_str_vec(payload, "packages")?;
            let pins_obj = payload
                .get("pins")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::runtime_error("Not an execution source snapshot"))?;
            let id = state.create(roots);
            let store = state.store_mut(id)?;
            for (path, fields) in pins_obj {
                let arr = fields
                    .as_array()
                    .filter(|a| a.len() == 4)
                    .ok_or_else(|| RpcError::value_error("pin snapshot tuple must have 4 items"))?;
                let mtime = arr[0]
                    .as_f64()
                    .ok_or_else(|| RpcError::value_error("invalid pin mtime"))?;
                let mtime_ns = arr[1]
                    .as_i64()
                    .ok_or_else(|| RpcError::value_error("invalid pin mtime_ns"))?;
                let size = arr[2]
                    .as_u64()
                    .ok_or_else(|| RpcError::value_error("invalid pin size"))?;
                let compressed_b64 = arr[3]
                    .as_str()
                    .ok_or_else(|| RpcError::value_error("invalid pin compressed_b64"))?;
                let compressed = BASE64
                    .decode(compressed_b64)
                    .map_err(|e| RpcError::value_error(format!("invalid base64: {e}")))?;
                store.pins.insert(
                    path.clone(),
                    PinEntry {
                        mtime,
                        mtime_ns,
                        size,
                        compressed,
                    },
                );
            }
            store.packages = packages.into_iter().collect();
            store.frozen_sources = store.pins.keys().cloned().collect();
            store.frozen = true;
            Ok(json!({ "id": id }))
        }
        "runtime.pinned_import.classify_frozen_miss" => {
            let id = req_u64(payload, "id")?;
            let fullname = req_str(payload, "fullname")?;
            let origin = req_str(payload, "origin")?;
            let has_locations = opt_bool(payload, "has_submodule_search_locations", false);
            let store = state.store(id)?;
            let abs_origin = abspath_lexical(origin, None);
            let mut import_root = PathBuf::from(&abs_origin);
            import_root.pop();
            let parents = fullname.matches('.').count() + usize::from(has_locations);
            for _ in 0..parents {
                import_root.pop();
            }
            let root_str = import_root.to_string_lossy().into_owned();
            let outside = store.roots.contains(&root_str);
            Ok(json!({ "outside_generation": outside }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.pinned_import op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_identity_is_deterministic_length_prefixed_sha256() {
        let mut st = PinnedImportState::default();
        let res = dispatch(
            &mut st,
            "runtime.pinned_import.source_identity",
            &json!({
                "sources": [
                    ["a.py", BASE64.encode(b"x = 1\n")],
                    ["b.py", BASE64.encode(b"y = 2\n")]
                ]
            }),
        )
        .unwrap();
        assert_eq!(res["sourceFiles"], 2);
        let sha = res["sourceSha256"].as_str().unwrap();
        assert_eq!(sha.len(), 64);

        // Verify exact byte layout independently.
        let mut h = Sha256::new();
        for (p, b) in [
            ("a.py", b"x = 1\n".as_slice()),
            ("b.py", b"y = 2\n".as_slice()),
        ] {
            h.update((p.len() as u64).to_le_bytes());
            h.update(p.as_bytes());
            h.update((b.len() as u64).to_le_bytes());
            h.update(b);
        }
        assert_eq!(sha, hex::encode(h.finalize()));
    }

    #[test]
    fn freeze_snapshot_restore_and_unchanged_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-pin-test-{}",
            crate::runtime::util::random_hex(6).unwrap()
        ));
        let pkg = dir.join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("__init__.py"), b"").unwrap();
        fs::write(pkg.join("mod_a.py"), b"V = 1\n").unwrap();
        let non_pkg = dir.join("data_dir");
        fs::create_dir_all(&non_pkg).unwrap();
        fs::write(non_pkg.join("ignored.py"), b"V = 2\n").unwrap();

        let mut st = PinnedImportState::default();
        let id = dispatch(
            &mut st,
            "runtime.pinned_import.create_store",
            &json!({"roots": [dir.to_string_lossy()]}),
        )
        .unwrap()["id"]
            .as_u64()
            .unwrap();

        let ident = dispatch(
            &mut st,
            "runtime.pinned_import.freeze",
            &json!({"id": id, "skip_packages": ["tests"], "extension_suffixes": [".so"]}),
        )
        .unwrap();
        assert_eq!(ident["sourceFiles"], 2);

        let spec_hit = dispatch(
            &mut st,
            "runtime.pinned_import.lookup_spec",
            &json!({
                "id": id,
                "fullname": "mypkg.mod_a",
                "entries": [pkg.to_string_lossy()],
                "filter_to_roots": false,
            }),
        )
        .unwrap();
        assert_eq!(
            spec_hit["origin"],
            pkg.join("mod_a.py").to_string_lossy().as_ref()
        );
        assert!(spec_hit["locations"].is_null());

        let unchanged = dispatch(
            &mut st,
            "runtime.pinned_import.unchanged_since_freeze",
            &json!({"id": id, "skip_packages": ["tests"], "extension_suffixes": [".so"]}),
        )
        .unwrap();
        assert_eq!(unchanged, json!(true));

        let snap = dispatch(
            &mut st,
            "runtime.pinned_import.export_snapshot",
            &json!({"id": id, "loaded": ["mypkg"]}),
        )
        .unwrap();
        assert_eq!(snap["format"], SNAPSHOT_FORMAT);

        let id2 = dispatch(&mut st, "runtime.pinned_import.restore_snapshot", &snap).unwrap()["id"]
            .as_u64()
            .unwrap();
        let ident2 = dispatch(
            &mut st,
            "runtime.pinned_import.identity",
            &json!({"id": id2}),
        )
        .unwrap();
        assert_eq!(ident, ident2);

        fs::write(pkg.join("mod_a.py"), b"V = 99\n").unwrap();
        let unchanged2 = dispatch(
            &mut st,
            "runtime.pinned_import.unchanged_since_freeze",
            &json!({"id": id, "skip_packages": ["tests"], "extension_suffixes": [".so"]}),
        )
        .unwrap();
        assert_eq!(unchanged2, json!(false));

        let _ = fs::remove_dir_all(&dir);
    }
}
