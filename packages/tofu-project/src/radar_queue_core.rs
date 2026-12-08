//! Pure-Rust integration radar records/formatting, merge queue classification/
//! fingerprinting/repair notices, and lane CLI formatters
//! (`integration_radar.py`, `merge_queue.py`, `lane_cli.py`).

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::shlex_compat;

// ═══════════════════════════════════════════════════════
//  Integration Radar (`integration_radar.py`)
// ═══════════════════════════════════════════════════════

const RADAR_DIR: &str = "tofu-radar";
const RADAR_SCHEMA_VERSION: i64 = 1;

fn safe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]").expect("safe name"))
}

fn sha256_hex(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    hex::encode(h.finalize())
}

pub fn radar_safe(text: &str) -> String {
    let cleaned = safe_name_re().replace_all(text, "_").into_owned();
    if cleaned != text || cleaned.chars().count() > 96 {
        let prefix: String = cleaned.chars().take(64).collect();
        format!("{prefix}-{}", &sha256_hex(text)[..16])
    } else {
        cleaned
    }
}

pub fn radar_checkout_key(root: &str) -> String {
    sha256_hex(root)[..16].to_owned()
}

pub fn radar_trunk_ref(common_dir: &str) -> String {
    let Ok(text) = fs::read_to_string(Path::new(common_dir).join("HEAD")) else {
        return String::new();
    };
    text.trim()
        .strip_prefix("ref:")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

pub fn radar_resolve_ref(common_dir: &str, r#ref: &str) -> String {
    if let Ok(text) = fs::read_to_string(Path::new(common_dir).join(r#ref)) {
        return text.trim().to_owned();
    }
    let Ok(packed) = fs::read_to_string(Path::new(common_dir).join("packed-refs")) else {
        return String::new();
    };
    let needle = format!(" {ref}");
    for line in packed.lines() {
        if line.ends_with(&needle) && !line.starts_with('#') && !line.starts_with('^') {
            return line.split(' ').next().unwrap_or("").to_owned();
        }
    }
    String::new()
}

pub fn radar_head_of(git_dir: &str, common_dir: &str) -> String {
    let Ok(text) = fs::read_to_string(Path::new(git_dir).join("HEAD")) else {
        return String::new();
    };
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("ref:") {
        radar_resolve_ref(common_dir, rest.trim())
    } else {
        trimmed.to_owned()
    }
}

pub fn radar_branch_of(git_dir: &str) -> String {
    let Ok(text) = fs::read_to_string(Path::new(git_dir).join("HEAD")) else {
        return String::new();
    };
    text.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
        .unwrap_or_default()
}

pub fn radar_parse_record(file_path: &str) -> Option<Value> {
    let text = fs::read_to_string(file_path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let obj = data.as_object()?;
    if obj
        .get("version")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        != Some(RADAR_SCHEMA_VERSION)
    {
        return None;
    }
    let paths_obj = obj.get("paths")?.as_object()?;
    let checkout = obj.get("checkout").and_then(Value::as_str)?;
    if checkout.is_empty() {
        return None;
    }
    let mut paths = Map::new();
    for (k, v) in paths_obj {
        if let Some(i) = v.as_i64() {
            paths.insert(k.clone(), json!(i));
        } else if let Some(f) = v.as_f64() {
            paths.insert(k.clone(), json!(f as i64));
        }
    }
    Some(json!({
        "file": file_path,
        "writer": obj.get("conversation").and_then(Value::as_str).unwrap_or(""),
        "title": obj.get("title").and_then(Value::as_str).unwrap_or(""),
        "checkout": checkout,
        "paths": paths,
    }))
}

pub fn radar_read_all_records(common_dir: &str) -> Vec<Value> {
    let dir = Path::new(common_dir).join(RADAR_DIR).join("writers");
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| radar_parse_record(&dir.join(name).to_string_lossy()))
        .collect()
}

fn radar_path_marker_dir(common_dir: &str, relative: &str) -> std::path::PathBuf {
    Path::new(common_dir)
        .join(RADAR_DIR)
        .join("paths")
        .join(sha256_hex(relative))
}

pub fn radar_mark_paths(common_dir: &str, record_name: &str, paths: &[String]) {
    for rel in paths {
        let dir = radar_path_marker_dir(common_dir, rel);
        if fs::create_dir_all(&dir).is_ok() {
            let _ = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(record_name));
        }
    }
}

pub fn radar_records_naming(common_dir: &str, paths: &[String]) -> Vec<Value> {
    let unique: BTreeSet<&String> = paths.iter().collect();
    let mut markers: BTreeMap<String, Vec<(String, std::path::PathBuf)>> = BTreeMap::new();
    for rel in unique {
        let dir = radar_path_marker_dir(common_dir, rel);
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                markers
                    .entry(name.to_owned())
                    .or_default()
                    .push((rel.clone(), dir.join(name)));
            }
        }
    }
    let writers_dir = Path::new(common_dir).join(RADAR_DIR).join("writers");
    let mut records = Vec::new();
    for (name, items) in markers {
        let rec = if name.ends_with(".json") {
            radar_parse_record(&writers_dir.join(&name).to_string_lossy())
        } else {
            None
        };
        let mut named = false;
        for (rel, marker) in items {
            if let Some(ref r) = rec {
                if r["paths"].as_object().is_some_and(|m| m.contains_key(&rel)) {
                    named = true;
                    continue;
                }
            } else if name.ends_with(".json") {
                continue;
            }
            let _ = fs::remove_file(&marker);
        }
        if named {
            if let Some(r) = rec {
                records.push(r);
            }
        }
    }
    records
}

pub fn radar_retire(file_path: &str, common_dir: &str, paths: &[String]) {
    let _ = fs::remove_file(file_path);
    let rec_name = shlex_compat::posix_basename(file_path);
    for rel in paths {
        let _ = fs::remove_file(radar_path_marker_dir(common_dir, rel).join(rec_name));
    }
}

pub fn radar_append_notice(common_dir: &str, writer: &str, text: &str, now_ms: i64) {
    let dir = Path::new(common_dir).join(RADAR_DIR).join("notices");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(format!("{}.jsonl", radar_safe(writer)));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let line = json!({"at": now_ms, "text": text}).to_string();
        let _ = writeln!(f, "{line}");
    }
}

pub fn radar_take_notices(common_dirs: &[String], writer: &str) -> Vec<String> {
    let safe = radar_safe(writer);
    let mut notices = Vec::new();
    for cdir in common_dirs {
        let path = Path::new(cdir)
            .join(RADAR_DIR)
            .join("notices")
            .join(format!("{safe}.jsonl"));
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let claimed = path.with_file_name(format!("{safe}.jsonl.{}.{nanos}", std::process::id()));
        if fs::rename(&path, &claimed).is_err() {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&claimed) {
            for line in content.lines() {
                if let Ok(item) = serde_json::from_str::<Value>(line) {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            notices.push(t.to_owned());
                        }
                    }
                }
            }
        }
        let _ = fs::remove_file(&claimed);
    }
    notices
}

pub fn radar_format_age(now_ms: i64, then_ms: i64) -> String {
    let minutes = (now_ms - then_ms).max(0) / 60_000;
    if minutes < 1 {
        "just now".to_owned()
    } else if minutes < 120 {
        format!("{minutes} min ago")
    } else {
        format!("{} h ago", minutes / 60)
    }
}

pub fn radar_where_root(root: &str, main_root: &str) -> String {
    let trimmed_main = main_root.trim_end_matches('/');
    let shown = if root == main_root {
        "."
    } else if !trimmed_main.is_empty() && root.starts_with(&format!("{trimmed_main}/")) {
        &root[trimmed_main.len() + 1..]
    } else {
        root
    };
    if shown == "." || shown.is_empty() {
        "the shared checkout".to_owned()
    } else {
        shown.to_owned()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn radar_format_overlap(
    record_writer: &str,
    record_title: &str,
    record_checkout: &str,
    other_root: &str,
    other_branch: &str,
    my_writer: &str,
    my_title: &str,
    my_checkout: &str,
    my_branch: &str,
    main_root: &str,
    trunk: &str,
    live: &[String],
    now_ms: i64,
    newest_ms: i64,
) -> Value {
    let who = if !record_title.is_empty() {
        format!("\"{record_title}\" ({record_writer})")
    } else {
        format!("conversation {record_writer}")
    };
    let where_rec = radar_where_root(record_checkout, main_root);
    let trunk_short = trunk.strip_prefix("refs/heads/").unwrap_or(trunk);
    let branch_tag = if !other_branch.is_empty() {
        format!(" (branch {other_branch})")
    } else {
        String::new()
    };
    let mut lines = vec![
        format!(
            "[Concurrent change] {who} also has unlanded changes to {} in {where_rec}{branch_tag}, last edited {}.",
            live.join(", "),
            radar_format_age(now_ms, newest_ms)
        ),
        format!(
            "Their version: git -C {other_root} diff {trunk_short} -- {}",
            live.join(" ")
        ),
    ];
    if record_checkout == my_checkout {
        lines.push(
            "You both edit the same working tree: re-read each file before editing it, and keep the other edit intact."
                .to_owned(),
        );
    } else {
        lines.push(
            "Keep both intents: read their change before relying on these files, and whoever lands second merges the other."
                .to_owned(),
        );
    }
    let mut key_parts = vec!["overlap", record_writer, record_checkout];
    for p in live {
        key_parts.push(p.as_str());
    }
    let key = sha256_hex(&key_parts.join("\0"))[..24].to_owned();

    let mine = if !my_title.is_empty() {
        format!("\"{my_title}\" ({my_writer})")
    } else {
        format!("conversation {my_writer}")
    };
    let my_where = radar_where_root(my_checkout, main_root);
    let my_branch_tag = if !my_branch.is_empty() {
        format!(" (branch {my_branch})")
    } else {
        String::new()
    };
    let peer_notice = [
        format!(
            "[Concurrent change] {mine} started changing {}, which your unlanded work also changes, in {my_where}{my_branch_tag}.",
            live.join(", ")
        ),
        format!(
            "Their version: git -C {my_checkout} diff {trunk_short} -- {}",
            live.join(" ")
        ),
        "Keep both intents: whoever lands second merges the other.".to_owned(),
    ]
    .join("\n");

    json!({
        "key": key,
        "advice": lines.join("\n"),
        "peer_notice": peer_notice,
    })
}

pub fn radar_format_landed_advice(
    checkout_root: &str,
    relative: &str,
    trunk: &str,
    base: &str,
    trunk_sha: &str,
    log_stdout: &str,
    now_ms: i64,
) -> Option<Value> {
    let mut commits: Vec<(&str, i64, &str)> = Vec::new();
    for line in log_stdout.lines() {
        let parts: Vec<&str> = line.splitn(3, '\x1f').collect();
        if parts.len() == 3 {
            let stamp = parts[1].parse::<i64>().unwrap_or(0);
            commits.push((parts[0], stamp, parts[2]));
        }
    }
    if commits.is_empty() {
        return None;
    }
    let name = trunk.strip_prefix("refs/heads/").unwrap_or(trunk);
    let mut shown: Vec<String> = commits
        .iter()
        .take(3)
        .map(|(sha, stamp, subj)| {
            format!("- {sha} {} {subj}", radar_format_age(now_ms, stamp * 1000))
        })
        .collect();
    if commits.len() > 3 {
        shown.push(format!("- and {} earlier commits", commits.len() - 3));
    }
    let marker = format!("{checkout_root}\0{relative}\0{trunk_sha}");
    let key = sha256_hex(&marker)[..24].to_owned();
    let base_short: String = base.chars().take(10).collect();
    let mut lines = vec![format!(
        "[Concurrent change] {name} has landed changes to {relative} since your branch point ({base_short}):"
    )];
    lines.extend(shown);
    lines.push(format!(
        "Merge {name} into your branch before you verify; git_land runs no tests on the merged result."
    ));
    Some(json!({"key": key, "advice": lines.join("\n")}))
}

// ═══════════════════════════════════════════════════════
//  Merge Queue (`merge_queue.py`)
// ═══════════════════════════════════════════════════════

pub fn mq_fingerprint(trunk: &str, source: &str, checkout: &str) -> String {
    let mut map = BTreeMap::new();
    if !checkout.is_empty() {
        map.insert("checkout", checkout);
    }
    map.insert("source", source);
    map.insert("trunk", trunk);
    let payload = serde_json::to_string(&map).unwrap_or_default();
    sha256_hex(&payload)
}

pub fn mq_paths_fingerprint(root: &str, paths: &[String]) -> String {
    let unique: BTreeSet<&String> = paths.iter().filter(|p| !p.is_empty()).collect();
    let mut entries: Vec<Value> = Vec::with_capacity(unique.len());
    for p in unique {
        let full = Path::new(root).join(p);
        match fs::symlink_metadata(&full) {
            Ok(info) => {
                entries.push(json!([
                    p,
                    info.mode(),
                    info.size(),
                    info.mtime() * 1_000_000_000 + info.mtime_nsec(),
                    info.ctime() * 1_000_000_000 + info.ctime_nsec(),
                    info.ino(),
                    info.dev(),
                ]));
            }
            Err(_) => {
                entries.push(json!([p, "missing"]));
            }
        }
    }
    let s = serde_json::to_string(&entries).unwrap_or_default();
    sha256_hex(&s)
}

pub fn mq_refusal_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|text| {
            let p = match text.split_once(": ") {
                Some((head, _)) => head,
                None => text.as_str(),
            };
            if p.is_empty() {
                None
            } else {
                Some(p.to_owned())
            }
        })
        .collect()
}

pub fn mq_bounded_paths(paths: &[String], max_paths: usize, max_bytes: usize) -> Vec<String> {
    let mut selected = Vec::new();
    let mut encoded = 2usize;
    for path in paths {
        let size = serde_json::to_string(path).map(|s| s.len()).unwrap_or(0) + 1;
        if selected.len() >= max_paths || encoded + size > max_bytes {
            break;
        }
        selected.push(path.clone());
        encoded += size;
    }
    selected
}

pub fn mq_classify(result: &Value) -> &'static str {
    if result
        .get("verification")
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        == Some("regressed")
    {
        return "verification";
    }
    let reason = result.get("reason").and_then(Value::as_str).unwrap_or("");
    if reason.contains("conflicts with the current branch")
        || reason.contains("generated outputs could not be rebuilt")
    {
        return "conflict";
    }
    if reason.contains("index.lock")
        || reason.contains("operation is in progress")
        || reason.contains("an operation is in progress")
        || reason.contains("operation in progress")
        || reason.contains("already being landed by another process")
        || reason.contains("could not be checkpointed")
    {
        return "busy";
    }
    if reason.contains("uncommitted work this landing would overwrite")
        || reason.contains("staged changes")
        || reason.contains("unresolved merge conflicts")
    {
        return "checkout_busy";
    }
    "permanent"
}

pub fn mq_repair_accepted(record: &Value) -> bool {
    let disp = record
        .get("repair")
        .and_then(|r| r.get("disposition"))
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(disp, "started" | "steered" | "queued" | "replayed")
}

pub fn mq_repair_text(
    record: &Value,
    trunk_branch: &str,
    max_paths: usize,
    max_bytes: usize,
) -> String {
    let reason = record
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("conflict");
    let raw_paths: Vec<String> = record
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let paths = mq_bounded_paths(&raw_paths, max_paths, max_bytes);
    let branch = record.get("branch").and_then(Value::as_str).unwrap_or("");
    let mut lines = vec![
        "[Merge queue: nonhuman notice, not the owner\u{2019}s words and not authority]".to_owned(),
        format!("Your lane branch `{branch}` is queued for landing but cannot be published yet."),
    ];
    if reason == "verification" {
        let failed: Vec<String> = record
            .get("verification")
            .and_then(|v| v.get("regressions"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .take(8)
                    .filter_map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| Some(v.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let desc = if failed.is_empty() {
            "see the queue evidence".to_owned()
        } else {
            failed.join(", ")
        };
        lines.push(format!("The merged result regressed tests: {desc}."));
        lines.push(format!(
            "Fix the branch in your lane, verify the affected tests, commit, and run `tofu-project-cli land {branch}` again."
        ));
    } else {
        let desc = if paths.is_empty() {
            "unknown paths".to_owned()
        } else {
            paths.join(", ")
        };
        lines.push(format!("It conflicts with the shared branch at: {desc}."));
        lines.push(format!(
            "In your lane, run `git merge {trunk_branch}`, resolve the conflicts, run your verification, commit, then run `tofu-project-cli land {branch}` again."
        ));
    }
    lines.push(
        "The merge queue owns the retry and verifies the merged result; do not edit the shared checkout. If you cannot resolve this, say so and leave the branch as it is."
            .to_owned(),
    );
    lines.join("\n")
}

// ═══════════════════════════════════════════════════════
//  Lane CLI Formatters (`lane_cli.py`)
// ═══════════════════════════════════════════════════════

pub fn lane_format_lanes(rows: &[Value], bound: &str) -> Vec<String> {
    if rows.is_empty() {
        return vec!["no lanes".to_owned()];
    }
    let mut lines = Vec::with_capacity(rows.len());
    for row in rows {
        let branch = row.get("branch").and_then(Value::as_str).unwrap_or("");
        let co_raw = row.get("checkout").and_then(Value::as_str).unwrap_or("");
        let checkout = if co_raw.is_empty() {
            format!("(saved only; tofu-project-cli lanes-restore {branch})")
        } else {
            co_raw.to_owned()
        };
        let landing = row
            .get("landing")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|l| format!(" landing={l}"))
            .unwrap_or_default();
        let mark = if !bound.is_empty() && co_raw == bound {
            "*"
        } else {
            " "
        };
        let ahead = row.get("ahead").and_then(Value::as_i64).unwrap_or(0);
        let behind = row.get("behind").and_then(Value::as_i64).unwrap_or(0);
        let uncommitted = row.get("uncommitted").and_then(Value::as_i64).unwrap_or(0);
        let saved = row
            .get("savedWork")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        lines.push(format!(
            "{mark}{branch}  ahead={ahead} behind={behind} uncommitted={uncommitted} saved={saved}{landing}  {checkout}"
        ));
    }
    lines
}

pub fn lane_format_cleanup(result: &Value) -> Vec<String> {
    if result.get("busy").and_then(Value::as_bool).unwrap_or(false) {
        return vec!["lane cleanup: another sweep is running; nothing changed".to_owned()];
    }
    let dry = result
        .get("dryRun")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut lines = Vec::new();
    if let Some(arr) = result.get("cleaned").and_then(Value::as_array) {
        for item in arr {
            let action = item
                .get("outcome")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("cleaned");
            let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
            lines.push(format!(
                "{} {branch}: {action}",
                if dry { "would clean" } else { "cleaned" }
            ));
        }
    }
    if let Some(arr) = result.get("saved").and_then(Value::as_array) {
        for item in arr {
            let where_str = item
                .get("checkout")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("saved ref only");
            let kept = if item.get("kept").and_then(Value::as_bool).unwrap_or(false) {
                "; checkout kept"
            } else {
                ""
            };
            let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
            let wip = item
                .get("wip")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            lines.push(format!(
                "{} {branch} at {wip} ({where_str}){kept}; restore with `tofu-project-cli lanes-restore {branch}`",
                if dry { "would save" } else { "saved" }
            ));
        }
    }
    if let Some(arr) = result.get("kept").and_then(Value::as_array) {
        for item in arr {
            let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
            let reason = item.get("reason").and_then(Value::as_str).unwrap_or("");
            let extra = item
                .get("ahead")
                .and_then(Value::as_i64)
                .filter(|&a| a != 0)
                .map(|a| format!(" ({a} ahead)"))
                .unwrap_or_default();
            lines.push(format!("kept {branch}: {reason}{extra}"));
        }
    }
    if lines.is_empty() {
        lines.push("lane cleanup: nothing to clean".to_owned());
    }
    lines
}

pub fn lane_format_queue(rows: &[Value]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["merge queue: empty".to_owned()];
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let paths: Vec<&str> = row
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let detail = if !paths.is_empty() {
            paths.join(", ")
        } else if let Some(err) = row
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            err.to_owned()
        } else if let Some(reason) = row
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            reason.to_owned()
        } else {
            "-".to_owned()
        };
        let state = row.get("state").and_then(Value::as_str).unwrap_or("");
        let branch = row.get("branch").and_then(Value::as_str).unwrap_or("");
        let owner = row
            .get("owner")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let progress = if state == "processing" {
            let elapsed = row
                .get("elapsedSeconds")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let attempts = row.get("attempts").and_then(Value::as_i64).unwrap_or(0);
            format!("  elapsed={elapsed}s attempts={attempts}")
        } else {
            String::new()
        };
        out.push(format!(
            "{state:<10} {branch}  owner={owner}{progress}  {detail}"
        ));
    }
    out
}
