//! Pure-Rust integration radar records/formatting, merge queue classification/
//! fingerprinting/repair notices, and lane CLI formatters
//! (`integration_radar`, `merge_queue`, `lane_cli`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::fs_compat::read_regular_nofollow_bounded;
use crate::shlex_compat;
use crate::worktree_prune::MAX_GIT_POINTER_BYTES;

fn read_regular_utf8_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes).ok()?;
    String::from_utf8(bytes).ok()
}

// ═══════════════════════════════════════════════════════
//  Integration Radar (`integration_radar`)
// ═══════════════════════════════════════════════════════

const RADAR_DIR: &str = "tofu-radar";
const RADAR_SCHEMA_VERSION: i64 = 1;

fn safe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]").expect("safe name"))
}

use tofu_bytes_util::sha256_hex_str as sha256_hex;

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
    let Some(text) =
        read_regular_utf8_bounded(&Path::new(common_dir).join("HEAD"), MAX_GIT_POINTER_BYTES)
    else {
        return String::new();
    };
    text.trim()
        .strip_prefix("ref:")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

pub fn radar_resolve_ref(common_dir: &str, r#ref: &str) -> String {
    match read_regular_nofollow_bounded(&Path::new(common_dir).join(r#ref), MAX_GIT_POINTER_BYTES) {
        Ok(bytes) => {
            return String::from_utf8(bytes)
                .map(|text| text.trim().to_owned())
                .unwrap_or_default();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return String::new(),
    }
    let Some(packed) = read_regular_utf8_bounded(
        &Path::new(common_dir).join("packed-refs"),
        MAX_PAYLOAD_BYTES as u64,
    ) else {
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
    let Some(text) =
        read_regular_utf8_bounded(&Path::new(git_dir).join("HEAD"), MAX_GIT_POINTER_BYTES)
    else {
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
    let Some(text) =
        read_regular_utf8_bounded(&Path::new(git_dir).join("HEAD"), MAX_GIT_POINTER_BYTES)
    else {
        return String::new();
    };
    text.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
        .unwrap_or_default()
}

pub fn radar_parse_record(file_path: &str) -> Option<Value> {
    let text = read_regular_utf8_bounded(Path::new(file_path), MAX_PAYLOAD_BYTES as u64)?;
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
        if let Some(content) = read_regular_utf8_bounded(&claimed, MAX_PAYLOAD_BYTES as u64) {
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
//  Merge Queue (`merge_queue`)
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
                    crate::fs_compat::meta_mode(&info),
                    info.len(),
                    crate::fs_compat::meta_mtime_ns(&info),
                    crate::fs_compat::meta_ctime_ns(&info),
                    crate::fs_compat::meta_ino(&info),
                    crate::fs_compat::meta_dev(&info),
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
//  Lane CLI Formatters (`lane_cli`)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;

    #[test]
    fn radar_records_refs_path_markers_and_atomic_notice_delivery() {
        let dir = TempDirGuard::new("radar-core-").unwrap();
        let common = dir.path().join(".git");
        fs::create_dir_all(common.join("refs/heads")).unwrap();
        fs::create_dir_all(common.join("tofu-radar/writers")).unwrap();
        fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let main_sha = "1".repeat(40);
        let packed_sha = "2".repeat(40);
        fs::write(common.join("refs/heads/main"), format!("{main_sha}\n")).unwrap();
        fs::write(
            common.join("packed-refs"),
            format!("# comment\n{packed_sha} refs/heads/packed\n"),
        )
        .unwrap();

        let common_str = common.to_str().unwrap();
        assert_eq!(radar_trunk_ref(common_str), "refs/heads/main");
        assert_eq!(radar_resolve_ref(common_str, "refs/heads/main"), main_sha);
        assert_eq!(
            radar_resolve_ref(common_str, "refs/heads/packed"),
            packed_sha
        );
        assert_eq!(radar_head_of(common_str, common_str), main_sha);
        assert_eq!(radar_branch_of(common_str), "main");

        // radar_safe keeps clean short ids and hashes unsafe/long names deterministically
        assert_eq!(radar_safe("conv_123-abc"), "conv_123-abc");
        let unsafe_name = radar_safe("a/b:c");
        assert!(unsafe_name.starts_with("a_b_c-"), "{unsafe_name}");
        assert_eq!(radar_checkout_key("/repo").len(), 16);

        // Writer record + path markers + lookup + retire
        let rec_path = common.join("tofu-radar/writers/w1.json");
        fs::write(
            &rec_path,
            json!({
                "version": 1,
                "conversation": "conv-1",
                "title": "Feature A",
                "checkout": "/repo/wt-a",
                "paths": {"src/lib.rs": 1000}
            })
            .to_string(),
        )
        .unwrap();
        let all = radar_read_all_records(common_str);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["writer"], "conv-1");

        radar_mark_paths(common_str, "w1.json", &["src/lib.rs".into()]);
        let hits = radar_records_naming(common_str, &["src/lib.rs".into()]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["title"], "Feature A");

        radar_retire(
            rec_path.to_str().unwrap(),
            common_str,
            &["src/lib.rs".into()],
        );
        assert!(radar_read_all_records(common_str).is_empty());

        // Notices are appended and atomically drained exactly once
        radar_append_notice(common_str, "conv-1", "first notice", 1000);
        radar_append_notice(common_str, "conv-1", "second notice", 2000);
        let drained = radar_take_notices(&[common_str.to_owned()], "conv-1");
        assert_eq!(drained, vec!["first notice", "second notice"]);
        assert!(radar_take_notices(&[common_str.to_owned()], "conv-1").is_empty());
    }

    #[test]
    fn merge_queue_classification_fingerprints_repair_and_lane_formatters() {
        assert_eq!(radar_format_age(100_000, 90_000), "just now");
        assert_eq!(
            radar_format_age(1_000_000, 1_000_000 - 300_000),
            "5 min ago"
        );
        assert_eq!(
            radar_format_age(20_000_000, 20_000_000 - 10_800_000),
            "3 h ago"
        );
        assert_eq!(radar_where_root("/repo", "/repo"), "the shared checkout");
        assert_eq!(radar_where_root("/repo/wt/a", "/repo"), "wt/a");

        assert_eq!(
            mq_classify(&json!({"verification": {"status": "regressed"}})),
            "verification"
        );
        assert_eq!(
            mq_classify(&json!({"reason": "branch conflicts with the current branch"})),
            "conflict"
        );
        assert_eq!(mq_classify(&json!({"reason": "index.lock exists"})), "busy");
        assert_eq!(
            mq_classify(&json!({"reason": "checkout has staged changes"})),
            "checkout_busy"
        );
        assert_eq!(
            mq_classify(&json!({"reason": "fatal bad ref"})),
            "permanent"
        );

        assert!(mq_repair_accepted(
            &json!({"repair": {"disposition": "queued"}})
        ));
        assert!(!mq_repair_accepted(
            &json!({"repair": {"disposition": "rejected"}})
        ));

        assert_eq!(
            mq_fingerprint("aaa", "bbb", "/repo"),
            mq_fingerprint("aaa", "bbb", "/repo")
        );
        assert_ne!(
            mq_fingerprint("aaa", "bbb", "/repo"),
            mq_fingerprint("aaa", "ccc", "/repo")
        );

        let bounded = mq_bounded_paths(&["a.rs".into(), "b.rs".into(), "c.rs".into()], 2, 100);
        assert_eq!(bounded, vec!["a.rs", "b.rs"]);

        let conflict_msg = mq_repair_text(
            &json!({"branch": "feat/x", "reason": "conflict", "paths": ["src/a.rs"]}),
            "main",
            10,
            256,
        );
        assert!(conflict_msg.contains("git merge main"));
        assert!(conflict_msg.contains("src/a.rs"));

        let verif_msg = mq_repair_text(
            &json!({"branch": "feat/x", "reason": "verification", "verification": {"regressions": ["test_auth"]}}),
            "main",
            10,
            256,
        );
        assert!(verif_msg.contains("regressed tests: test_auth"));

        assert_eq!(lane_format_lanes(&[], ""), vec!["no lanes"]);
        let lanes = lane_format_lanes(
            &[
                json!({"branch": "feat", "checkout": "/wt/feat", "ahead": 2, "behind": 0, "uncommitted": 1, "landing": "queued"}),
            ],
            "/wt/feat",
        );
        assert!(
            lanes[0].starts_with("* feat") || lanes[0].contains("feat  ahead=2"),
            "{lanes:?}"
        );
        assert!(lanes[0].contains("landing=queued"));

        assert_eq!(
            lane_format_cleanup(&json!({"busy": true})),
            vec!["lane cleanup: another sweep is running; nothing changed"]
        );
        assert_eq!(
            lane_format_cleanup(&json!({})),
            vec!["lane cleanup: nothing to clean"]
        );
        assert_eq!(lane_format_queue(&[]), vec!["merge queue: empty"]);
        let q = lane_format_queue(&[json!({
            "state": "processing",
            "branch": "feat/1",
            "owner": "agent-a",
            "elapsedSeconds": 12,
            "attempts": 2,
            "paths": ["a.rs", "b.rs"]
        })]);
        assert!(
            q[0].contains("elapsed=12s attempts=2") && q[0].contains("a.rs, b.rs"),
            "{q:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_fifos_in_radar_reads() {
        use crate::fs_compat::make_fifo;
        use crate::state_file::run_nonblocking_fifo;
        use std::os::unix::fs::symlink;

        let dir = TempDirGuard::new("radar-nf-").unwrap();
        let common = dir.path().join(".git");
        fs::create_dir_all(common.join("refs/heads")).unwrap();
        fs::create_dir_all(common.join("tofu-radar/notices")).unwrap();
        let common_s = common.to_string_lossy().into_owned();
        let sha = "a".repeat(40);
        fs::write(
            common.join("packed-refs"),
            format!("{sha} refs/heads/packed\n"),
        )
        .unwrap();

        let real_head = dir.path().join("real-head");
        fs::write(&real_head, "ref: refs/heads/packed\n").unwrap();
        symlink(&real_head, common.join("HEAD")).unwrap();
        assert_eq!(radar_trunk_ref(&common_s), "");
        assert_eq!(radar_head_of(&common_s, &common_s), "");
        assert_eq!(radar_branch_of(&common_s), "");
        fs::remove_file(common.join("HEAD")).unwrap();

        let head_fifo = common.join("HEAD");
        make_fifo(&head_fifo);
        let c1 = common_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&head_fifo, "radar HEAD", move || (
                radar_trunk_ref(&c1),
                radar_head_of(&c1, &c1),
                radar_branch_of(&c1),
            )),
            (String::new(), String::new(), String::new())
        );

        let real_ref = dir.path().join("real-ref");
        fs::write(&real_ref, format!("{sha}\n")).unwrap();
        let loose_packed = common.join("refs/heads/packed");
        symlink(&real_ref, &loose_packed).unwrap();
        assert_eq!(radar_resolve_ref(&common_s, "refs/heads/packed"), "");
        fs::remove_file(&loose_packed).unwrap();

        let loose_fifo = common.join("refs/heads/fifo");
        make_fifo(&loose_fifo);
        let c2 = common_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&loose_fifo, "radar loose ref", move || {
                radar_resolve_ref(&c2, "refs/heads/fifo")
            }),
            ""
        );

        let real_packed = dir.path().join("real-packed");
        fs::write(&real_packed, format!("{sha} refs/heads/packed\n")).unwrap();
        fs::remove_file(common.join("packed-refs")).unwrap();
        symlink(&real_packed, common.join("packed-refs")).unwrap();
        assert_eq!(radar_resolve_ref(&common_s, "refs/heads/packed"), "");
        fs::remove_file(common.join("packed-refs")).unwrap();

        let packed_fifo = common.join("packed-refs");
        make_fifo(&packed_fifo);
        let c3 = common_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&packed_fifo, "radar packed-refs", move || {
                radar_resolve_ref(&c3, "refs/heads/packed")
            }),
            ""
        );

        let real_rec = dir.path().join("real-rec.json");
        fs::write(
            &real_rec,
            json!({"version": 1, "checkout": "/repo", "paths": {"a.rs": 1}}).to_string(),
        )
        .unwrap();
        let sym_rec = dir.path().join("sym-rec.json");
        symlink(&real_rec, &sym_rec).unwrap();
        assert_eq!(radar_parse_record(&sym_rec.to_string_lossy()), None);
        let fifo_rec = dir.path().join("fifo-rec.json");
        make_fifo(&fifo_rec);
        let fr = fifo_rec.to_string_lossy().into_owned();
        assert_eq!(
            run_nonblocking_fifo(&fifo_rec, "radar_parse_record", move || {
                radar_parse_record(&fr)
            }),
            None
        );

        let real_notice = dir.path().join("real-notice.jsonl");
        let notice_body = json!({"at": 1, "text": "secret"}).to_string() + "\n";
        fs::write(&real_notice, &notice_body).unwrap();
        let notice_path = common.join("tofu-radar/notices/conv-s.jsonl");
        symlink(&real_notice, &notice_path).unwrap();
        assert!(radar_take_notices(std::slice::from_ref(&common_s), "conv-s").is_empty());
        assert_eq!(fs::read_to_string(&real_notice).unwrap(), notice_body);

        let notice_fifo = common.join("tofu-radar/notices/conv-f.jsonl");
        make_fifo(&notice_fifo);
        let c4 = common_s.clone();
        assert!(
            run_nonblocking_fifo(&notice_fifo, "radar_take_notices", move || {
                radar_take_notices(&[c4], "conv-f")
            })
            .is_empty()
        );
    }

    #[test]
    fn rejects_oversized_radar_files() {
        use crate::worktree_prune::MAX_GIT_POINTER_BYTES;
        use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

        let dir = TempDirGuard::new("radar-sz-").unwrap();
        let common = dir.path().join(".git");
        fs::create_dir_all(common.join("refs/heads")).unwrap();
        fs::create_dir_all(common.join("tofu-radar/notices")).unwrap();
        let common_s = common.to_string_lossy().into_owned();
        let ptr_over = MAX_GIT_POINTER_BYTES as usize + 1;
        let pay_over = MAX_PAYLOAD_BYTES + 1;
        let sha = "b".repeat(40);
        fs::write(common.join("refs/heads/main"), format!("{sha}\n")).unwrap();

        let mut head = b"ref: refs/heads/main".to_vec();
        head.resize(ptr_over, b' ');
        fs::write(common.join("HEAD"), &head).unwrap();
        assert_eq!(radar_trunk_ref(&common_s), "");
        assert_eq!(radar_head_of(&common_s, &common_s), "");
        assert_eq!(radar_branch_of(&common_s), "");

        let mut loose = sha.as_bytes().to_vec();
        loose.resize(ptr_over, b' ');
        fs::write(common.join("refs/heads/main"), &loose).unwrap();
        assert_eq!(radar_resolve_ref(&common_s, "refs/heads/main"), "");

        let tail = format!("\n{sha} refs/heads/packed\n");
        let mut big = vec![b' '; pay_over - tail.len()];
        big[0] = b'#';
        big.extend_from_slice(tail.as_bytes());
        fs::write(common.join("packed-refs"), &big).unwrap();
        assert_eq!(radar_resolve_ref(&common_s, "refs/heads/packed"), "");

        let rec = dir.path().join("big-rec.json");
        big.clear();
        big.extend_from_slice(
            json!({"version": 1, "checkout": "/repo", "paths": {"a.rs": 1}})
                .to_string()
                .as_bytes(),
        );
        big.resize(pay_over, b' ');
        fs::write(&rec, &big).unwrap();
        assert_eq!(radar_parse_record(&rec.to_string_lossy()), None);

        let notice = common.join("tofu-radar/notices/conv-big.jsonl");
        big.clear();
        big.extend_from_slice(json!({"at": 1, "text": "too-big"}).to_string().as_bytes());
        big.resize(pay_over - 1, b' ');
        big.push(b'\n');
        fs::write(&notice, &big).unwrap();
        assert!(radar_take_notices(&[common_s], "conv-big").is_empty());
    }
}
