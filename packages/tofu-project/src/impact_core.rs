//! Pure-Rust observation merging, dependency construction, affected-file
//! evaluation, and impact test planning for `lib/project_mod/impact_selection.py`.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::landing_core::{imp_conftest_chain, imp_digest, imp_tree_listings, imp_unit_of};

const MODULE_UNIT: &str = "<module>";
const ALL_UNITS_MARKER: &str = "*";

#[derive(Default)]
struct ObsBucket {
    units: HashMap<String, HashSet<String>>,
    data: HashSet<String>,
    dirs: HashSet<String>,
    opaque: bool,
    failed: HashSet<String>,
    fixtures: HashSet<String>,
    collected: HashSet<String>,
    executed: HashSet<String>,
    skipped: HashSet<String>,
}

fn merge_line(target: &mut ObsBucket, line: &Value) {
    if let Some(units) = line.get("units").and_then(Value::as_object) {
        for (path, names_val) in units {
            if let Some(arr) = names_val.as_array() {
                let entry = target.units.entry(path.clone()).or_default();
                for name in arr.iter().filter_map(Value::as_str) {
                    entry.insert(imp_unit_of(name));
                }
            }
        }
    }
    if let Some(arr) = line.get("data").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str) {
            target.data.insert(s.to_owned());
        }
    }
    if let Some(arr) = line.get("dirs").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str) {
            target.dirs.insert(s.to_owned());
        }
    }
    if line.get("opaque").and_then(Value::as_bool).unwrap_or(false) {
        target.opaque = true;
    }
}

fn merge_bucket(target: &mut ObsBucket, src: &ObsBucket) {
    for (path, names) in &src.units {
        target
            .units
            .entry(path.clone())
            .or_default()
            .extend(names.iter().cloned());
    }
    target.data.extend(src.data.iter().cloned());
    target.dirs.extend(src.dirs.iter().cloned());
    if src.opaque {
        target.opaque = true;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DepScope {
    WholeFile,
    AllUnits,
    Named(BTreeSet<String>),
}

fn need_dep(
    deps: &mut BTreeMap<String, (String, DepScope)>,
    blobs: &HashMap<String, String>,
    path: &str,
    scope: DepScope,
) {
    let entry = deps.entry(path.to_owned()).or_insert_with(|| {
        (
            blobs.get(path).cloned().unwrap_or_default(),
            DepScope::Named(BTreeSet::new()),
        )
    });
    match (&mut entry.1, scope) {
        (DepScope::WholeFile, _) | (_, DepScope::WholeFile) => {
            entry.1 = DepScope::WholeFile;
        }
        (DepScope::AllUnits, _) | (_, DepScope::AllUnits) => {
            entry.1 = DepScope::AllUnits;
        }
        (DepScope::Named(existing), DepScope::Named(added)) => {
            existing.extend(added);
        }
    }
}

fn scope_from_names(names: &HashSet<String>) -> DepScope {
    if names.len() == 1 && names.contains(ALL_UNITS_MARKER) {
        DepScope::AllUnits
    } else {
        DepScope::Named(names.iter().cloned().collect())
    }
}

fn by_code_scope(path: &str) -> DepScope {
    if path.ends_with(".py") {
        DepScope::AllUnits
    } else {
        DepScope::WholeFile
    }
}

/// Convert raw observations + pre-computed conftest units into Record dicts.
#[allow(clippy::too_many_arguments)]
pub fn records_from_observations(
    observations: &[Value],
    tests: &[String],
    blobs: &HashMap<String, String>,
    tree_id: &str,
    refs: &HashMap<String, HashSet<String>>,
    global_inputs: &HashMap<String, String>,
    conftest_units_map: &HashMap<String, Vec<String>>,
) -> Vec<Value> {
    let mut fixtures: HashMap<String, ObsBucket> = HashMap::new();
    let mut files: HashMap<String, ObsBucket> = HashMap::new();
    let mut import_time: HashMap<String, HashMap<String, HashSet<String>>> = HashMap::new();

    for line in observations {
        let kind = line.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "import-time" => {
                let module = line
                    .get("module")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let executed = import_time.entry(module).or_default();
                if let Some(units) = line.get("units").and_then(Value::as_object) {
                    for (path, names_val) in units {
                        if let Some(arr) = names_val.as_array() {
                            let set = executed.entry(path.clone()).or_default();
                            for name in arr.iter().filter_map(Value::as_str) {
                                set.insert(imp_unit_of(name));
                            }
                        }
                    }
                }
            }
            "fixture" => {
                if let Some(key) = line.get("key").and_then(Value::as_str) {
                    let bucket = fixtures.entry(key.to_owned()).or_default();
                    merge_line(bucket, line);
                }
            }
            "file" => {
                if let Some(test) = line.get("test").and_then(Value::as_str) {
                    let bucket = files.entry(test.to_owned()).or_default();
                    for (field, target) in [
                        ("failed", &mut bucket.failed),
                        ("fixtures", &mut bucket.fixtures),
                        ("collected", &mut bucket.collected),
                        ("executed", &mut bucket.executed),
                        ("skipped", &mut bucket.skipped),
                    ] {
                        if let Some(arr) = line.get(field).and_then(Value::as_array) {
                            for s in arr.iter().filter_map(Value::as_str) {
                                target.insert(s.to_owned());
                            }
                        }
                    }
                    merge_line(bucket, line);
                }
            }
            _ => {}
        }
    }

    // Lazily compute directory listings once if any record needs dirs.
    let mut listings_cache: Option<HashMap<String, String>> = None;
    let empty_digest = imp_digest("");

    let mut records: Vec<Value> = Vec::new();
    for test in tests {
        let Some(observed) = files.get(test) else {
            continue;
        };
        if observed.collected.is_empty()
            || !observed.skipped.is_empty()
            || !observed.collected.is_subset(&observed.executed)
        {
            continue;
        }
        let mut merged = ObsBucket::default();
        merge_bucket(&mut merged, observed);
        for key in &observed.fixtures {
            if let Some(fix) = fixtures.get(key) {
                merge_bucket(&mut merged, fix);
            }
        }
        let mut executed_paths: HashSet<String> = merged.units.keys().cloned().collect();
        let test_refs = refs.get(test);
        let mut seed_modules: HashSet<String> = executed_paths.clone();
        if let Some(r) = test_refs {
            seed_modules.extend(r.iter().cloned());
        }
        for module in &seed_modules {
            if let Some(it) = import_time.get(module) {
                executed_paths.extend(it.keys().cloned());
            }
        }
        if executed_paths.iter().any(|p| !blobs.contains_key(p)) {
            merged.opaque = true;
        }

        // Build dependencies
        let mut deps: BTreeMap<String, (String, DepScope)> = BTreeMap::new();
        for (path, names) in &merged.units {
            if path.ends_with("conftest.py") {
                continue;
            }
            let mut s: BTreeSet<String> = names.iter().cloned().collect();
            s.insert(MODULE_UNIT.to_owned());
            need_dep(&mut deps, blobs, path, DepScope::Named(s));
        }
        if let Some(r) = test_refs {
            for path in r {
                let scope = if merged.opaque || !path.ends_with(".py") {
                    DepScope::WholeFile
                } else {
                    let mut s = BTreeSet::new();
                    s.insert(MODULE_UNIT.to_owned());
                    DepScope::Named(s)
                };
                need_dep(&mut deps, blobs, path, scope);
            }
        }
        for path in &merged.data {
            if !path.ends_with("conftest.py") {
                need_dep(&mut deps, blobs, path, DepScope::WholeFile);
            }
        }
        need_dep(&mut deps, blobs, test, DepScope::WholeFile);

        for path in imp_conftest_chain(test, None) {
            if !blobs.contains_key(&path) || !path.ends_with(".py") {
                need_dep(&mut deps, blobs, &path, by_code_scope(&path));
                continue;
            }
            let mut names: HashSet<String> = match conftest_units_map.get(&path) {
                Some(list) => list.iter().cloned().collect(),
                None => [ALL_UNITS_MARKER.to_owned()].into_iter().collect(),
            };
            // Match Python: `{MODULE_UNIT, *names} | observed['units'].get(path, set())`
            // Wait: if `names` was `{ALL_UNITS[0]}` (`{"*"}`), adding MODULE_UNIT produces
            // `["*", "<module>"]` which is NOT equal to `ALL_UNITS` (`["*"]`), wait!
            // Check exact Python line 519:
            // `need(path, {MODULE_UNIT, *names} | observed['units'].get(path, set()))`
            // In Python, `names` is a `set`, so `{MODULE_UNIT, *names}` is NEVER `== ['*']`
            // because `ALL_UNITS` is a list `['*']` while `{...}` is a `set`!
            // Keep exact Python semantics: pass Named set with MODULE_UNIT + names + merged.units[path].
            names.insert(MODULE_UNIT.to_owned());
            if let Some(obs_units) = merged.units.get(&path) {
                names.extend(obs_units.iter().cloned());
            }
            let set: BTreeSet<String> = names.into_iter().collect();
            need_dep(&mut deps, blobs, &path, DepScope::Named(set));
        }

        let basename = test.rsplit('/').next().unwrap_or(test);
        for (path, scope) in global_inputs {
            if scope == "ALL" || basename.starts_with(scope.as_str()) {
                need_dep(&mut deps, blobs, path, by_code_scope(path));
            }
        }

        let py_modules: Vec<String> = deps
            .keys()
            .filter(|p| p.ends_with(".py"))
            .cloned()
            .collect();
        for module in py_modules {
            if let Some(it) = import_time.get(&module) {
                for (path, names) in it {
                    need_dep(&mut deps, blobs, path, scope_from_names(names));
                }
            }
        }

        // Convert deps to JSON
        let mut deps_json = Map::new();
        for (path, (blob, scope)) in deps {
            let scope_val = match scope {
                DepScope::WholeFile => Value::Null,
                DepScope::AllUnits => json!([ALL_UNITS_MARKER]),
                DepScope::Named(set) => Value::Array(set.into_iter().map(Value::String).collect()),
            };
            deps_json.insert(path, json!([blob, scope_val]));
        }

        // Compute directory listings
        let mut dirs_json = Map::new();
        if !merged.dirs.is_empty() {
            let cache = listings_cache.get_or_insert_with(|| {
                let all_paths: Vec<String> = blobs.keys().cloned().collect();
                let map_val = imp_tree_listings(&all_paths, &[]);
                map_val
                    .into_iter()
                    .filter_map(|(k, v)| Some((k, v.as_str()?.to_owned())))
                    .collect()
            });
            for d in &merged.dirs {
                let digest = cache.get(d).unwrap_or(&empty_digest);
                dirs_json.insert(d.clone(), Value::String(digest.clone()));
            }
        }

        let mut failed: Vec<String> = observed.failed.iter().cloned().collect();
        failed.sort();
        let outcome = if failed.is_empty() {
            "passed"
        } else {
            "failed"
        };
        records.push(json!({
            "test": test,
            "tree": tree_id,
            "outcome": outcome,
            "failed": failed,
            "opaque": merged.opaque,
            "deps": deps_json,
            "dirs": dirs_json,
        }));
    }
    records
}

fn check_deps_against_pair(
    record: &Value,
    before_blobs: Option<&HashMap<String, String>>,
    after_blobs: &HashMap<String, String>,
    before_listings: Option<&HashMap<String, String>>,
    after_listings: &HashMap<String, String>,
    known_fps: &HashMap<String, Option<HashMap<String, String>>>,
    missing_blobs: &mut BTreeSet<String>,
) -> Option<String> {
    let empty_digest = imp_digest("");
    if let Some(deps) = record.get("deps").and_then(Value::as_object) {
        for (path, pair) in deps {
            let Some(arr) = pair.as_array() else {
                continue;
            };
            let recorded_blob = arr.first().and_then(Value::as_str).unwrap_or("");
            let before_blob = match before_blobs {
                Some(map) => map.get(path).map(String::as_str).unwrap_or(""),
                None => recorded_blob,
            };
            let after_blob = after_blobs.get(path).map(String::as_str).unwrap_or("");
            if before_blob == after_blob {
                continue;
            }
            let names_val = arr.get(1).unwrap_or(&Value::Null);
            if before_blob.is_empty()
                || after_blob.is_empty()
                || names_val.is_null()
                || !path.ends_with(".py")
            {
                return Some(path.clone());
            }
            let have_before = known_fps.contains_key(before_blob);
            let have_after = known_fps.contains_key(after_blob);
            if !have_before || !have_after {
                if !have_before {
                    missing_blobs.insert(before_blob.to_owned());
                }
                if !have_after {
                    missing_blobs.insert(after_blob.to_owned());
                }
                continue;
            }
            let before_fp = known_fps.get(before_blob).and_then(|o| o.as_ref());
            let after_fp = known_fps.get(after_blob).and_then(|o| o.as_ref());
            let (Some(bf), Some(af)) = (before_fp, after_fp) else {
                return Some(path.clone());
            };
            if let Some(names) = names_val.as_array() {
                if names.len() == 1 && names[0].as_str() == Some(ALL_UNITS_MARKER) {
                    if bf != af {
                        return Some(path.clone());
                    }
                } else if names
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|n| bf.get(n) != af.get(n))
                {
                    return Some(path.clone());
                }
            }
        }
    }
    if !missing_blobs.is_empty() {
        return None;
    }
    if let Some(dirs) = record.get("dirs").and_then(Value::as_object) {
        for (directory, recorded_val) in dirs {
            let before_d = match before_listings {
                Some(map) => map
                    .get(directory)
                    .map(String::as_str)
                    .unwrap_or(empty_digest.as_str()),
                None => recorded_val.as_str().unwrap_or(""),
            };
            let after_d = after_listings
                .get(directory)
                .map(String::as_str)
                .unwrap_or(empty_digest.as_str());
            if before_d != after_d {
                return Some(if directory.is_empty() {
                    "the repository root".to_owned()
                } else {
                    directory.clone()
                });
            }
        }
    }
    Some(String::new())
}

pub fn affected_check(
    record: &Value,
    tree_blobs: &HashMap<String, String>,
    tree_listings: &HashMap<String, String>,
    known_fps: &HashMap<String, Option<HashMap<String, String>>>,
) -> Value {
    let mut missing = BTreeSet::new();
    match check_deps_against_pair(
        record,
        None,
        tree_blobs,
        None,
        tree_listings,
        known_fps,
        &mut missing,
    ) {
        Some(changed) => json!({"done": true, "changed": changed, "need_blobs": []}),
        None => {
            json!({"done": false, "changed": "", "need_blobs": missing.into_iter().collect::<Vec<_>>()})
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn plan_step(
    records: &HashMap<String, Value>,
    tests: &[String],
    static_map: &HashMap<String, String>,
    tip_blobs: &HashMap<String, String>,
    merged_blobs: &HashMap<String, String>,
    tip_listings: &HashMap<String, String>,
    merged_listings: &HashMap<String, String>,
    known_fps: &HashMap<String, Option<HashMap<String, String>>>,
) -> Value {
    let mut need_blobs: BTreeSet<String> = BTreeSet::new();
    let mut run: Map<String, Value> = Map::new();
    let mut skipped: usize = 0;
    let mut recorded: usize = 0;

    for test in tests {
        let reason = static_map.get(test);
        let Some(record) = records.get(test) else {
            if let Some(r) = reason {
                run.insert(
                    test.clone(),
                    Value::String(format!("not yet recorded; {r}")),
                );
            }
            continue;
        };
        recorded += 1;
        let opaque = record
            .get("opaque")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if opaque && reason.is_some() {
            run.insert(
                test.clone(),
                Value::String("selected test has inputs outside the recorded snapshot".to_owned()),
            );
            continue;
        }
        let mut local_missing = BTreeSet::new();
        let changed = check_deps_against_pair(
            record,
            None,
            merged_blobs,
            None,
            merged_listings,
            known_fps,
            &mut local_missing,
        );
        if !local_missing.is_empty() {
            need_blobs.extend(local_missing);
            continue;
        }
        let changed = changed.unwrap_or_default();
        if !changed.is_empty() {
            if !opaque && reason.is_none() {
                let mut diff_missing = BTreeSet::new();
                let diff = check_deps_against_pair(
                    record,
                    Some(tip_blobs),
                    merged_blobs,
                    Some(tip_listings),
                    merged_listings,
                    known_fps,
                    &mut diff_missing,
                );
                if !diff_missing.is_empty() {
                    need_blobs.extend(diff_missing);
                    continue;
                }
                if diff.unwrap_or_default().is_empty() {
                    skipped += 1;
                } else {
                    run.insert(
                        test.clone(),
                        Value::String(format!("executed code changed in {changed}")),
                    );
                }
            } else {
                run.insert(
                    test.clone(),
                    Value::String(format!("executed code changed in {changed}")),
                );
            }
        } else if record.get("outcome").and_then(Value::as_str) == Some("failed") {
            let mut tip_missing = BTreeSet::new();
            let tip_changed = check_deps_against_pair(
                record,
                None,
                tip_blobs,
                None,
                tip_listings,
                known_fps,
                &mut tip_missing,
            );
            if !tip_missing.is_empty() {
                need_blobs.extend(tip_missing);
                continue;
            }
            if !tip_changed.unwrap_or_default().is_empty() {
                run.insert(
                    test.clone(),
                    Value::String(
                        "previously failing; the current branch differs from its recorded run"
                            .to_owned(),
                    ),
                );
            } else {
                skipped += 1;
            }
        } else {
            skipped += 1;
        }
    }

    if !need_blobs.is_empty() {
        return json!({
            "done": false,
            "need_blobs": need_blobs.into_iter().collect::<Vec<_>>(),
        });
    }
    json!({
        "done": true,
        "run": run,
        "skipped": skipped,
        "recorded": recorded,
        "need_blobs": [],
    })
}
