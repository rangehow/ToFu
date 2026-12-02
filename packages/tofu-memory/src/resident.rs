//! Stateful per-directory resident memory listing engine (MSRV 1.85, zero unsafe).
//!
//! Owns directory snapshot state, generation tracking, O(1) merged-corpus caching,
//! concurrent write-overlay tracking, persisted-snapshot diffing, and atomic
//! snapshot persistence. Python keeps only the thin `threading.Condition` wait
//! coordination, background refresh worker thread, and mockable directory walk hooks.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::storage::{
    merge_listing_snapshots, persist_snapshot_file,
};

#[derive(Debug, Clone, PartialEq)]
pub struct ResidentEntry {
    pub name: String,
    pub record: Map<String, Value>,
    pub fingerprint: Option<[i64; 5]>,
    pub reusable: bool,
}

impl ResidentEntry {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("entry must be an object")?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or("entry.name must be str")?
            .to_string();
        let record = obj
            .get("record")
            .and_then(Value::as_object)
            .ok_or("entry.record must be object")?
            .clone();
        let fingerprint = match obj.get("fingerprint") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) if arr.len() == 5 => {
                let mut fp = [0i64; 5];
                for (i, elem) in arr.iter().enumerate() {
                    fp[i] = elem.as_i64().ok_or("fingerprint element must be int")?;
                }
                Some(fp)
            }
            _ => return Err("entry.fingerprint must be null or 5-int array".into()),
        };
        let reusable = obj
            .get("reusable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Self {
            name,
            record,
            fingerprint,
            reusable,
        })
    }

    pub fn to_json(&self) -> Value {
        let fp = match self.fingerprint {
            Some(f) => json!([f[0], f[1], f[2], f[3], f[4]]),
            None => Value::Null,
        };
        json!({
            "name": self.name,
            "record": Value::Object(self.record.clone()),
            "fingerprint": fp,
            "reusable": self.reusable,
        })
    }

    fn sort_key(&self) -> (bool, &str) {
        let is_pkg = self
            .record
            .get("is_package")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        (is_pkg, self.name.as_str())
    }
}

#[derive(Debug, Default)]
struct DirState {
    entries: Option<Vec<ResidentEntry>>,
    walked_at: f64,
    generation: u64,
    refreshing: bool,
    refresh_queued: bool,
    written: HashSet<String>,
    walk_required: bool,
    persisted: Option<Vec<Map<String, Value>>>,
}

impl DirState {
    fn request_refresh(&mut self) -> bool {
        if self.refreshing {
            self.refresh_queued = true;
            return false;
        }
        self.refreshing = true;
        true
    }

    fn continue_refresh(&mut self, force_stop: bool) -> bool {
        if !force_stop && self.refresh_queued {
            self.refresh_queued = false;
            return true;
        }
        self.refresh_queued = false;
        self.refreshing = false;
        false
    }
}

type DirKey = (String, String);

#[derive(Debug, Default)]
pub struct ResidentListingStore {
    next_gen: u64,
    directories: HashMap<DirKey, DirState>,
    merged: Option<(Vec<DirKey>, Vec<u64>, Vec<Map<String, Value>>)>,
}

impl ResidentListingStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn bump_gen(&mut self) -> u64 {
        self.next_gen += 1;
        self.next_gen
    }

    fn dir_mut(&mut self, key: DirKey) -> &mut DirState {
        self.directories.entry(key).or_default()
    }

    pub fn begin_snapshot(&mut self, path: String, scope: String) -> Value {
        let state = self.dir_mut((path, scope));
        if state.entries.is_none() && state.refreshing {
            return json!({"action": "wait"});
        }
        if state.entries.is_none() {
            state.refreshing = true;
            return json!({
                "action": "load",
                "walk_required": state.walk_required,
            });
        }
        let generation = state.generation;
        let walked_at = state.walked_at;
        let start_refresh = state.request_refresh();
        json!({
            "action": "hit",
            "generation": generation,
            "walked_at": walked_at,
            "start_refresh": start_refresh,
        })
    }

    pub fn finish_load(
        &mut self,
        path: String,
        scope: String,
        source: &str,
        persisted_records: Option<Vec<Map<String, Value>>>,
    ) -> Value {
        let state = self.dir_mut((path, scope));
        if source == "persisted" {
            state.persisted = persisted_records;
        }
        let generation = state.generation;
        let walked_at = state.walked_at;
        state.refreshing = false;
        state.refresh_queued = false;
        let start_refresh = state.request_refresh();
        json!({
            "generation": generation,
            "walked_at": walked_at,
            "start_refresh": start_refresh,
        })
    }

    pub fn abort_load(&mut self, path: String, scope: String) {
        let state = self.dir_mut((path, scope));
        state.refreshing = false;
    }

    pub fn eligible_merge(
        &mut self,
        keys: Vec<DirKey>,
        generations: Vec<u64>,
        walked_ats: Vec<f64>,
        sources: Vec<String>,
        now_secs: f64,
        want_details: bool,
    ) -> Value {
        let rows: Vec<Map<String, Value>> = match &self.merged {
            Some((cached_keys, cached_gens, cached_rows))
                if cached_keys == &keys && cached_gens == &generations =>
            {
                cached_rows.clone()
            }
            _ => {
                let dir_records: Vec<Vec<Map<String, Value>>> = keys
                    .iter()
                    .map(|k| {
                        self.directories
                            .get(k)
                            .and_then(|s| s.entries.as_ref())
                            .map(|ents| ents.iter().map(|e| e.record.clone()).collect())
                            .unwrap_or_default()
                    })
                    .collect();
                let merged = merge_listing_snapshots(&dir_records);
                self.merged = Some((keys, generations, merged.clone()));
                merged
            }
        };

        let details = if want_details {
            let has_walked = sources.iter().any(|s| s == "walked");
            let has_persisted = sources.iter().any(|s| s == "persisted");
            let listing = if has_walked {
                "walked"
            } else if has_persisted {
                "persisted"
            } else {
                "resident"
            };
            let oldest = walked_ats
                .iter()
                .copied()
                .reduce(f64::min);
            let age_ms = match oldest {
                None => 0.0,
                Some(ts) => (now_secs - ts).max(0.0) * 1000.0,
            };
            json!({
                "listing": listing,
                "snapshotAgeMs": age_ms,
            })
        } else {
            Value::Null
        };

        json!({
            "rows": Value::Array(rows.into_iter().map(Value::Object).collect()),
            "details": details,
        })
    }

    pub fn begin_note_write(&mut self, path: String, scope: String, name: String) -> bool {
        let state = self.dir_mut((path, scope));
        if state.refreshing || state.entries.is_none() {
            state.written.insert(name);
        }
        state.entries.is_some()
    }

    pub fn apply_note_write(
        &mut self,
        path: String,
        scope: String,
        name: &str,
        entry: Option<ResidentEntry>,
        read_failed: bool,
    ) -> bool {
        let key = (path, scope);
        if read_failed {
            let state = self.dir_mut(key);
            state.entries = None;
            state.walk_required = true;
            return false;
        }
        let is_loaded = self
            .directories
            .get(&key)
            .and_then(|s| s.entries.as_ref())
            .is_some();
        if !is_loaded {
            return false;
        }
        let next_gen = self.bump_gen();
        let state = self.dir_mut(key);
        let Some(entries) = state.entries.as_mut() else {
            return false;
        };
        entries.retain(|e| e.name != name);
        if let Some(new_entry) = entry {
            entries.push(new_entry);
            entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        }
        state.generation = next_gen;
        state.request_refresh()
    }

    pub fn get_entries(&self, path: &str, scope: &str) -> Value {
        match self
            .directories
            .get(&(path.to_string(), scope.to_string()))
            .and_then(|s| s.entries.as_ref())
        {
            None => Value::Null,
            Some(ents) => Value::Array(ents.iter().map(ResidentEntry::to_json).collect()),
        }
    }

    pub fn publish_step(
        &mut self,
        path: String,
        scope: String,
        entries: Vec<ResidentEntry>,
        walked_at: f64,
    ) -> Value {
        let key = (path, scope);
        let written: Vec<String> = {
            let state = self.dir_mut(key.clone());
            state.written.drain().collect()
        };
        if !written.is_empty() {
            return json!({"done": false, "written": written});
        }
        let unchanged = self
            .directories
            .get(&key)
            .and_then(|s| s.entries.as_ref())
            .map(|cur| cur == &entries)
            .unwrap_or(false);
        let next_gen = if !unchanged {
            Some(self.bump_gen())
        } else {
            None
        };
        let state = self.dir_mut(key);
        if let Some(g) = next_gen {
            state.entries = Some(entries);
            state.generation = g;
        }
        state.walked_at = walked_at;
        state.walk_required = false;
        json!({"done": true})
    }

    pub fn requeue_written(&mut self, path: String, scope: String, names: Vec<String>) {
        let state = self.dir_mut((path, scope));
        for n in names {
            state.written.insert(n);
        }
    }

    pub fn continue_refresh(&mut self, path: String, scope: String, force_stop: bool) -> bool {
        let state = self.dir_mut((path, scope));
        state.continue_refresh(force_stop)
    }

    pub fn store_if_changed(
        &mut self,
        path: String,
        scope: String,
        data_dir: &str,
        walked_at: f64,
    ) -> Value {
        let key = (path.clone(), scope.clone());
        let Some(state) = self.directories.get_mut(&key) else {
            return json!({"stored": false});
        };
        let Some(entries) = state.entries.as_ref() else {
            return json!({"stored": false});
        };
        let records: Vec<Map<String, Value>> = entries.iter().map(|e| e.record.clone()).collect();
        if state.persisted.as_ref() == Some(&records) {
            return json!({"stored": false});
        }
        let pairs: Vec<(String, Map<String, Value>)> = entries
            .iter()
            .map(|e| (e.name.clone(), e.record.clone()))
            .collect();
        match persist_snapshot_file(data_dir, &path, &scope, &pairs, walked_at) {
            Ok(()) => {
                state.persisted = Some(records);
                json!({"stored": true})
            }
            Err(err) => json!({"stored": false, "error": err}),
        }
    }
}

/// Merge replaced names into `entries` and return entries sorted in walk order `(is_package, name)`.
pub fn merge_written_entries(
    mut entries: Vec<ResidentEntry>,
    replaced_names: &HashSet<String>,
    replacements: Vec<ResidentEntry>,
) -> Vec<ResidentEntry> {
    entries.retain(|e| !replaced_names.contains(&e.name));
    entries.extend(replacements);
    entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(name: &str, id: &str, is_pkg: bool) -> ResidentEntry {
        let mut rec = Map::new();
        rec.insert("id".into(), json!(id));
        rec.insert("name".into(), json!(id));
        rec.insert("description".into(), json!("desc"));
        rec.insert("trigger".into(), json!(""));
        rec.insert("enabled".into(), json!(true));
        rec.insert("tags".into(), json!([]));
        rec.insert("scope".into(), json!("project"));
        rec.insert("filepath".into(), json!(format!("/tmp/{name}")));
        rec.insert("is_package".into(), json!(is_pkg));
        rec.insert("package_dir".into(), json!(""));
        rec.insert("eligible".into(), json!(true));
        ResidentEntry {
            name: name.into(),
            record: rec,
            fingerprint: None,
            reusable: false,
        }
    }

    #[test]
    fn resident_lifecycle_and_overlay_ordering() {
        let mut store = ResidentListingStore::new();
        let begin = store.begin_snapshot("/tmp/a".into(), "project".into());
        assert_eq!(begin["action"], "load");
        let wait = store.begin_snapshot("/tmp/a".into(), "project".into());
        assert_eq!(wait["action"], "wait");

        assert!(store.begin_note_write("/tmp/a".into(), "project".into(), "z.md".into()) == false);
        let step1 = store.publish_step(
            "/tmp/a".into(),
            "project".into(),
            vec![mk_entry("a.md", "a", false)],
            100.0,
        );
        assert_eq!(step1["done"], false);
        assert_eq!(step1["written"], json!(["z.md"]));

        let merged = merge_written_entries(
            vec![mk_entry("a.md", "a", false), mk_entry("pkg", "pkg", true)],
            &HashSet::from(["z.md".into()]),
            vec![mk_entry("z.md", "z", false)],
        );
        assert_eq!(
            merged.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["a.md", "z.md", "pkg"]
        );

        let step2 = store.publish_step("/tmp/a".into(), "project".into(), merged, 100.0);
        assert_eq!(step2["done"], true);
        let fin = store.finish_load("/tmp/a".into(), "project".into(), "walked", None);
        assert_eq!(fin["start_refresh"], true);
        let gen = fin["generation"].as_u64().unwrap();
        let out = store.eligible_merge(
            vec![("/tmp/a".into(), "project".into())],
            vec![gen],
            vec![100.0],
            vec!["walked".into()],
            100.5,
            true,
        );
        assert_eq!(out["rows"].as_array().unwrap().len(), 2);
        assert_eq!(out["details"]["listing"], "walked");
    }

    #[test]
    fn refresh_requested_while_running_is_queued() {
        let mut store = ResidentListingStore::new();
        let begin = store.begin_snapshot("/tmp/q".into(), "project".into());
        assert_eq!(begin["action"], "load");
        store.publish_step(
            "/tmp/q".into(),
            "project".into(),
            vec![mk_entry("q.md", "q", false)],
            1.0,
        );
        let first = store.finish_load("/tmp/q".into(), "project".into(), "walked", None);
        assert_eq!(first["start_refresh"], true);
        let during = store.begin_snapshot("/tmp/q".into(), "project".into());
        assert_eq!(during["action"], "hit");
        assert_eq!(during["start_refresh"], false);
        assert!(store.continue_refresh("/tmp/q".into(), "project".into(), false));
        assert!(!store.continue_refresh("/tmp/q".into(), "project".into(), false));
    }
}
