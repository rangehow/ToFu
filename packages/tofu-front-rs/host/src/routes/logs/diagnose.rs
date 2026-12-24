//! Storage-independent native diagnostics scanner and `/api/v4/logs/diagnostics` handler.

use super::*;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

pub(super) async fn handle_diagnostics(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Some(v4_forbidden(
            method,
            "Missing required scope admin",
            path,
            request_id,
        ));
    }
    let window_hours: f64 = match query_param(query, "window_hours").filter(|s| !s.is_empty()) {
        None => 24.0,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => {
                return Some(v4_bad_request(
                    method,
                    "invalid numeric parameter",
                    path,
                    request_id,
                ));
            }
        },
    };
    let max_items: i64 = match query_param(query, "max_items").filter(|s| !s.is_empty()) {
        None => 20,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "invalid numeric parameter",
                    path,
                    request_id,
                ));
            }
        },
    };
    let max_bytes: i64 = match query_param(query, "max_bytes").filter(|s| !s.is_empty()) {
        None => 32 * 1024,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "invalid numeric parameter",
                    path,
                    request_id,
                ));
            }
        },
    };
    if !(0.05..=720.0).contains(&window_hours) {
        return Some(v4_bad_request(
            method,
            "invalid window_hours (0.05..720)",
            path,
            request_id,
        ));
    }
    if !(1..=100).contains(&max_items) {
        return Some(v4_bad_request(
            method,
            "invalid max_items (1..100)",
            path,
            request_id,
        ));
    }
    if !(4096..=131_072).contains(&max_bytes) {
        return Some(v4_bad_request(
            method,
            "invalid max_bytes (4096..131072)",
            path,
            request_id,
        ));
    }
    let mut selectors = Map::new();
    for key in ["request_id", "conversation_id", "task_id", "trace_id"] {
        if let Some(val) = query_param(query, key) {
            let cleaned: String = val.trim().chars().take(128).collect();
            if !cleaned.is_empty() {
                selectors.insert(key.to_owned(), Value::String(cleaned));
            }
        }
    }
    let req_user_id = ctx
        .owner_user_id
        .map(|id| id.to_string())
        .unwrap_or_default();
    let log_dir = routes.logs_dir();
    let data_dir = routes.data_dir();
    let Some(report) = crate::spawn_blocking(move || {
        diagnose_logs_native(
            &log_dir,
            &data_dir,
            window_hours,
            max_items as usize,
            max_bytes as usize,
            &selectors,
            &req_user_id,
            true,
        )
    })
    .await
    .ok()
    .flatten() else {
        return Some(crate::routes::v4_internal_error(
            method,
            "Failed to run native log diagnostics",
            path,
            request_id,
        ));
    };
    Some(v4_conditional_read_response(
        method, headers, &report, request_id,
    ))
}

const DIAG_POLICY_STREAMS: [(&str, &str); 24] = [
    ("app", "app.log"),
    ("access", "access.log"),
    ("error", "error.log"),
    ("vendor", "vendor.log"),
    ("frontend", "frontend.log"),
    ("desktop_client_diag", "desktop_client_diag.log"),
    ("incident", "incident.jsonl"),
    ("audit", "audit.log"),
    ("server_console", "server-console.log"),
    ("server_manager", "server-manager.log"),
    ("native_storage_host", "native-storage-host.log"),
    ("supervisor_tofu", "supervisor_tofu.log"),
    ("supervisor_watchdog", "supervisor-watchdog.log"),
    ("watchdog", "watchdog.log"),
    ("storage_postgres", "storage-postgresql.log"),
    ("raw_sse_anomaly", "raw_sse_anomaly.log"),
    ("raw_sse", "raw_sse.log"),
    ("cgroup_pressure", "cgroup_pressure.log"),
    ("faulthandler_legacy", "faulthandler.log"),
    ("faulthandler_process", "tofu_faulthandler_*.log"),
    ("desktop_console", "desktop.log"),
    ("desktop_agent_console", "desktop-agent.log"),
    ("desktop_adapter_console", "adapter.log"),
    ("supervisor_server_console", "supervisor-server.log"),
];

fn diag_total_budget_bytes() -> u64 {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    let default_mb: u64 = 1024;
    if let Ok(raw) = std::env::var("TOFU_LOG_TOTAL_BUDGET_BYTES") {
        if !raw.is_empty() {
            let v = raw.trim().parse::<u64>().unwrap_or(default_mb * MIB);
            return v.clamp(64 * MIB, 16 * GIB);
        }
    }
    if let Ok(raw) = std::env::var("TOFU_LOG_TOTAL_BUDGET_MB") {
        if !raw.is_empty() {
            let v = raw.trim().parse::<u64>().unwrap_or(default_mb);
            return v.clamp(64, 16 * 1024) * MIB;
        }
    }
    default_mb * MIB
}

fn bound_diag_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(128);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    let reserve = format!("\n… <log policy omitted {} chars> …\n", chars.len())
        .chars()
        .count();
    let available = limit.saturating_sub(reserve).max(32);
    let head = ((available as f64) * 0.62) as usize;
    let tail = available - head;
    let head_str: String = chars[..head].iter().collect();
    let tail_str: String = chars[chars.len() - tail..].iter().collect();
    let omitted = chars.len() - head - tail;
    format!("{head_str}\n… <log policy omitted {omitted} chars> …\n{tail_str}")
}

fn diag_level_number(level: &str) -> i32 {
    match level {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" => 30,
        "ERROR" => 40,
        "CRITICAL" => 50,
        _ => 0,
    }
}

fn parse_diag_timestamp(val: Option<&Value>) -> f64 {
    const MAX_SAFE: f64 = 253_402_300_799.0;
    match val {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite() && (0.0..=MAX_SAFE).contains(f))
            .unwrap_or(0.0),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.len() < 19 {
                return 0.0;
            }
            let b = t.as_bytes();
            let parse2 = |o: usize| t.get(o..o + 2).and_then(|x| x.parse::<i32>().ok());
            let Some(year) = t.get(0..4).and_then(|x| x.parse::<i32>().ok()) else {
                return 0.0;
            };
            let (Some(month), Some(day), Some(hour), Some(minute), Some(second)) =
                (parse2(5), parse2(8), parse2(11), parse2(14), parse2(17))
            else {
                return 0.0;
            };
            if b.get(4) != Some(&b'-')
                || b.get(7) != Some(&b'-')
                || !matches!(b.get(10), Some(b'T' | b' '))
                || b.get(13) != Some(&b':')
                || b.get(16) != Some(&b':')
            {
                return 0.0;
            }
            let dt = CivilDateTime {
                year,
                month: month as u32,
                day: day as u32,
                hour: hour as u32,
                minute: minute as u32,
                second: second as u32,
                microsecond: 0,
                weekday: 0,
            };
            let mut secs = unix_secs_from_civil(&dt) as f64;
            let rest = &t[19..];
            let mut pos = 0;
            if rest.starts_with('.') {
                let mut end = 1;
                while end < rest.len() && rest.as_bytes()[end].is_ascii_digit() {
                    end += 1;
                }
                if let Ok(frac) = format!("0{}", &rest[..end]).parse::<f64>() {
                    secs += frac;
                }
                pos = end;
            }
            let tz = &rest[pos..];
            if tz.len() >= 6 && matches!(tz.as_bytes()[0], b'+' | b'-') && tz.as_bytes()[3] == b':'
            {
                if let (Some(th), Some(tm)) = (
                    tz.get(1..3).and_then(|x| x.parse::<i64>().ok()),
                    tz.get(4..6).and_then(|x| x.parse::<i64>().ok()),
                ) {
                    let off = (th * 3600 + tm * 60) as f64;
                    if tz.as_bytes()[0] == b'+' {
                        secs -= off;
                    } else {
                        secs += off;
                    }
                }
            }
            if secs.is_finite() && (0.0..=MAX_SAFE).contains(&secs) {
                secs
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

fn diag_rotation_family(base: &Path) -> Vec<PathBuf> {
    let Some(parent) = base.parent() else {
        return Vec::new();
    };
    let Some(fname) = base.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{fname}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut candidates: Vec<(bool, u128, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let is_active = name == fname;
        let is_backup = name
            .strip_prefix(&prefix)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !is_active && !is_backup {
            continue;
        }
        let Ok(sym) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if sym.file_type().is_symlink() || !sym.is_file() {
            continue;
        }
        let mtime = sym
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        candidates.push((is_active, mtime, name, p));
    }
    candidates.sort_by(|a, b| (b.0, b.1, &b.2).cmp(&(a.0, a.1, &a.2)));
    candidates.into_iter().map(|c| c.3).collect()
}

fn diag_tail_lines(path: &Path, max_bytes: usize) -> (Vec<String>, usize, bool, bool) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (Vec::new(), 0, false, true);
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return (Vec::new(), 0, false, true);
    };
    let keep = (size as usize).min(max_bytes);
    let start = size.saturating_sub(keep as u64);
    let mut starts_on_boundary = false;
    if start > 0 && file.seek(SeekFrom::Start(start - 1)).is_ok() {
        let mut b = [0u8; 1];
        if file.read_exact(&mut b).is_ok() {
            starts_on_boundary = b[0] == b'\n';
        }
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (Vec::new(), 0, false, true);
    }
    let mut buf = vec![0u8; keep];
    let Ok(used) = file.read(&mut buf) else {
        return (Vec::new(), 0, false, true);
    };
    buf.truncate(used);
    let slice = if start > 0 && !starts_on_boundary {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => &[][..],
        }
    } else {
        &buf[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    (lines, used, size > keep as u64, false)
}

#[derive(Default)]
struct DiagScan {
    remaining: usize,
    scanned: usize,
    paths: Vec<String>,
    truncated: bool,
    read_errors: i64,
}

impl DiagScan {
    fn read(&mut self, file: &Path) -> Option<Vec<String>> {
        if self.remaining == 0 {
            self.truncated = true;
            return None;
        }
        let (lines, used, omitted, failed) = diag_tail_lines(file, self.remaining);
        self.remaining = self.remaining.saturating_sub(used);
        self.scanned += used;
        self.truncated |= omitted;
        if failed {
            self.read_errors += 1;
        }
        self.paths.push(file.to_string_lossy().into_owned());
        Some(lines)
    }
}

pub(super) fn diagnose_logs_native(
    log_dir: &Path,
    data_dir: &Path,
    window_hours: f64,
    max_items: usize,
    max_output_bytes: usize,
    selectors: &Map<String, Value>,
    requesting_user_id: &str,
    include_all_users: bool,
) -> Option<Value> {
    let current = (now_millis() as f64) / 1000.0;
    let hours = window_hours.clamp(0.05, 720.0);
    let cutoff = current - hours * 3600.0;
    let scan_limit = 8 * 1024 * 1024usize;
    let root = std::fs::canonicalize(log_dir).unwrap_or_else(|_| log_dir.to_path_buf());

    struct DiagBucket {
        fingerprint: String,
        level: String,
        logger: String,
        template: String,
        exception: String,
        source: String,
        event: String,
        count: i64,
        checkpoints: i64,
        first_seen_epoch: f64,
        last_seen_epoch: f64,
        sample: String,
        correlations: [BTreeSet<String>; 4],
    }

    let sel_keys = ["request_id", "conversation_id", "task_id", "trace_id"];
    let mut buckets: HashMap<String, DiagBucket> = HashMap::new();
    let mut timeline: Vec<(f64, i64, Value)> = Vec::new();
    let mut invalid = 0i64;
    let mut journal_parsed = 0i64;
    let mut records = 0i64;
    let mut corr_occ = [0i64; 4];
    let mut scan = DiagScan {
        remaining: scan_limit,
        ..DiagScan::default()
    };

    let mut add_entry = |buckets: &mut HashMap<String, DiagBucket>,
                         fp: &str,
                         entry: &Map<String, Value>,
                         ts: f64,
                         delta: i64| {
        let lvl = {
            let s = val_str(entry.get("level"));
            if s.is_empty() {
                "WARNING".to_owned()
            } else {
                s
            }
        };
        let logger_name = {
            let s = val_str(entry.get("logger"));
            if s.is_empty() {
                "unknown".to_owned()
            } else {
                s
            }
        };
        let bucket = buckets.entry(fp.to_owned()).or_insert_with(|| DiagBucket {
            fingerprint: fp.chars().take(64).collect(),
            level: lvl.chars().take(16).collect(),
            logger: logger_name.chars().take(256).collect(),
            template: bound_diag_text(&val_str(entry.get("template")), 300),
            exception: bound_diag_text(&val_str(entry.get("exception")), 160),
            source: val_str(entry.get("source")).chars().take(200).collect(),
            event: val_str(entry.get("event")).chars().take(128).collect(),
            count: 0,
            checkpoints: 0,
            first_seen_epoch: ts,
            last_seen_epoch: ts,
            sample: bound_diag_text(&val_str(entry.get("sample")), 700),
            correlations: Default::default(),
        });
        bucket.count += delta;
        bucket.checkpoints += 1;
        if ts < bucket.first_seen_epoch {
            bucket.first_seen_epoch = ts;
        }
        if ts >= bucket.last_seen_epoch {
            bucket.last_seen_epoch = ts;
            bucket.sample = bound_diag_text(&val_str(entry.get("sample")), 700);
            let src = val_str(entry.get("source"));
            if !src.is_empty() {
                bucket.source = src.chars().take(200).collect();
            }
            let exc = val_str(entry.get("exception"));
            if !exc.is_empty() {
                bucket.exception = exc.chars().take(200).collect();
            }
            let ev = val_str(entry.get("event"));
            if !ev.is_empty() {
                bucket.event = ev.chars().take(200).collect();
            }
        }
        if diag_level_number(&lvl) > diag_level_number(&bucket.level) {
            bucket.level = lvl.clone();
        }
        for (k_idx, key) in sel_keys.iter().enumerate() {
            let val: String = val_str(entry.get(*key)).chars().take(128).collect();
            if !val.is_empty() {
                corr_occ[k_idx] += delta;
                if bucket.correlations[k_idx].len() < 8 {
                    bucket.correlations[k_idx].insert(val);
                }
            }
        }
    };

    for file_path in diag_rotation_family(&root.join("incident.jsonl")) {
        let Some(lines) = scan.read(&file_path) else {
            break;
        };
        for line in lines {
            let Ok(Value::Object(mut entry)) = serde_json::from_str::<Value>(&line) else {
                invalid += 1;
                continue;
            };
            journal_parsed += 1;
            let ts = parse_diag_timestamp(entry.get("timestamp"));
            if ts < cutoff {
                continue;
            }
            let sel_ok = selectors.iter().all(|(k, expected)| {
                let Some(exp) = expected.as_str() else {
                    return true;
                };
                entry.get(k).and_then(Value::as_str).unwrap_or("") == exp
            });
            if !sel_ok {
                continue;
            }
            if !include_all_users && !requesting_user_id.is_empty() {
                let entry_user = val_str(entry.get("user_id"));
                if entry_user != requesting_user_id {
                    continue;
                }
            }
            let (fp, recovered_template) = incident_fingerprint(&entry);
            if let Some(template) = recovered_template {
                if val_str(entry.get("sample")).is_empty()
                    && val_str(entry.get("template")).is_empty()
                {
                    return None;
                }
                entry.insert("template".to_owned(), Value::String(template));
            }
            let delta = val_i64(entry.get("occurrence_delta")).clamp(1, 1_000_000_000);
            add_entry(&mut buckets, &fp, &entry, ts, delta);
            records += 1;
            let checkpoint = json!({
                "timestamp": entry.get("timestamp").cloned().unwrap_or(Value::Null),
                "level": entry.get("level").cloned().unwrap_or(Value::Null),
                "fingerprint": entry.get("fingerprint").cloned().unwrap_or(Value::Null),
                "event": val_str(entry.get("event")),
                "request_id": val_str(entry.get("request_id")),
                "sample": bound_diag_text(&val_str(entry.get("sample")), 240),
            });
            timeline.push((ts, records, checkpoint));
        }
    }

    let fallback_allowed =
        selectors.is_empty() && (requesting_user_id.is_empty() || include_all_users);
    let mut used_legacy = false;
    let mut used_managed = false;
    // The fallback evidence pass owns the same bounded scan budget as the
    // incident journal. When the journal produced no in-window buckets, parsed
    // journal lines (a large or stale journal rotation) may have consumed the
    // whole budget; reset it once so they cannot hide the live Rust streams.
    // A budget filled by unparseable bytes keeps the original stop, and
    // `scan.truncated` stays set because those journal bytes were still
    // omitted.
    let journal_parsed_without_invalid = journal_parsed > 0 && invalid == 0;
    if buckets.is_empty()
        && fallback_allowed
        && (scan.remaining > 0 || journal_parsed_without_invalid)
    {
        if scan.remaining == 0 {
            scan.remaining = scan_limit;
        }
        for (fname, managed) in [
            ("native-storage-host.log", true),
            ("server-manager.log", true),
            ("server-console.log", true),
            ("error.log", false),
        ] {
            for file_path in diag_rotation_family(&root.join(fname)) {
                let Some(lines) = scan.read(&file_path) else {
                    break;
                };
                let mut stream_records = 0i64;
                for (level, logger, text, timestamp_ms) in replay_log_lines_slice(&lines) {
                    let ts = timestamp_ms as f64 / 1000.0;
                    if ts <= 0.0 || ts < cutoff {
                        continue;
                    }
                    let sample = bound_diag_text(&text, 2_000);
                    let (fingerprint, template) = fingerprint_text(&level, &logger, &sample, None);
                    let entry = Map::from_iter([
                        ("level".to_owned(), Value::String(level)),
                        ("logger".to_owned(), Value::String(logger)),
                        ("template".to_owned(), Value::String(template)),
                        ("sample".to_owned(), Value::String(sample)),
                    ]);
                    add_entry(&mut buckets, &fingerprint, &entry, ts, 1);
                    records += 1;
                    stream_records += 1;
                }
                if stream_records > 0 {
                    if managed {
                        used_managed = true;
                    } else {
                        used_legacy = true;
                    }
                }
            }
        }
    }

    let mut ordered: Vec<DiagBucket> = buckets.into_values().collect();
    ordered.sort_by(|a, b| {
        diag_level_number(&b.level)
            .cmp(&diag_level_number(&a.level))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| {
                b.last_seen_epoch
                    .partial_cmp(&a.last_seen_epoch)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.fingerprint.cmp(&b.fingerprint))
    });
    let total_occurrences: i64 = ordered.iter().map(|b| b.count).sum();
    let unique_fingerprints = ordered.len();

    let incidents: Vec<Value> = ordered
        .into_iter()
        .take(max_items)
        .map(|b| {
            let mut m = Map::new();
            let push_ne = |m: &mut Map<String, Value>, k: &str, v: String| {
                if !v.is_empty() {
                    m.insert(k.to_owned(), Value::String(v));
                }
            };
            push_ne(&mut m, "fingerprint", b.fingerprint);
            push_ne(&mut m, "level", b.level);
            push_ne(&mut m, "logger", b.logger);
            push_ne(&mut m, "template", b.template);
            push_ne(&mut m, "exception", b.exception);
            push_ne(&mut m, "source", b.source);
            push_ne(&mut m, "event", b.event);
            m.insert("count".to_owned(), Value::from(b.count));
            m.insert("checkpoints".to_owned(), Value::from(b.checkpoints));
            push_ne(&mut m, "sample", bound_diag_text(&b.sample, 500));
            m.insert(
                "first_seen".to_owned(),
                Value::String(utc_iso_from_f64(b.first_seen_epoch)),
            );
            m.insert(
                "last_seen".to_owned(),
                Value::String(utc_iso_from_f64(b.last_seen_epoch)),
            );
            m.insert(
                "age_seconds".to_owned(),
                Value::from(((current - b.last_seen_epoch) as i64).max(0)),
            );
            let mut corr_map = Map::new();
            for (k_idx, key) in sel_keys.iter().enumerate() {
                if !b.correlations[k_idx].is_empty() {
                    corr_map.insert(
                        (*key).to_owned(),
                        Value::Array(
                            b.correlations[k_idx]
                                .iter()
                                .cloned()
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
            }
            if !corr_map.is_empty() {
                m.insert("correlations".to_owned(), Value::Object(corr_map));
            }
            Value::Object(m)
        })
        .collect();

    timeline.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    let tl_out: Vec<Value> = timeline
        .into_iter()
        .take(20.min(max_items))
        .map(|(_, _, cp)| cp)
        .collect();

    // Build log directory inventory
    let budget_bytes = diag_total_budget_bytes();
    let mut inv_files: Vec<(u64, String, Value)> = Vec::new();
    let mut inv_unmanaged: Vec<Value> = Vec::new();
    let mut inv_insecure: Vec<Value> = Vec::new();
    let mut inv_total = 0u64;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(sym) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if sym.file_type().is_symlink() || !sym.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            let size = sym.len();
            inv_total = inv_total.saturating_add(size);
            let mut family = "";
            for &(stream, fname) in &DIAG_POLICY_STREAMS {
                if name == fname {
                    family = stream;
                    break;
                }
            }
            if family.is_empty() {
                for &(stream, fname) in &DIAG_POLICY_STREAMS {
                    if !fname.contains('*') && name.starts_with(&format!("{fname}.")) {
                        family = stream;
                        break;
                    }
                }
            }
            if family.is_empty()
                && name
                    .strip_prefix("tofu_faulthandler_")
                    .and_then(|r| r.strip_suffix(".log"))
                    .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
            {
                family = "faulthandler_process";
            }
            let mtime = sym
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let row = json!({
                "name": name,
                "bytes": size,
                "modified": utc_iso_from_f64(mtime),
                "family": if family.is_empty() { "unmanaged" } else { family },
            });
            if family.is_empty() {
                inv_unmanaged.push(row.clone());
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = sym.permissions().mode() & 0o7777;
                    if mode != 0o600 {
                        inv_insecure.push(json!({
                            "name": name,
                            "mode": format!("{mode:04o}"),
                            "expected_mode": "0600",
                        }));
                    }
                }
            }
            inv_files.push((size, name, row));
        }
    }
    inv_files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let file_count = inv_files.len();
    let largest_files: Vec<Value> = inv_files.into_iter().take(16).map(|x| x.2).collect();
    let insecure_count = inv_insecure.len();
    inv_unmanaged.truncate(24);
    inv_insecure.truncate(24);
    let over_budget_bytes = inv_total.saturating_sub(budget_bytes);

    let maintenance_val: Value = read_regular_nofollow_to_string_bounded(
        &data_dir.join("log-maintenance-last.json"),
        MAX_FRAME_BODY_BYTES,
    )
    .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .map(|v| {
            let count_arr = |k: &str| {
                v.get(k)
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)
            };
            let errs: Vec<Value> = v
                .get("errors")
                .and_then(Value::as_array)
                .map(|a| a.iter().take(10).cloned().collect())
                .unwrap_or_default();
            json!({
                "timestamp": v.get("timestamp").cloned().unwrap_or(Value::Null),
                "dry_run": v.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
                "skipped": v.get("skipped").and_then(Value::as_bool).unwrap_or(false),
                "before_bytes": v.get("before_bytes").cloned().unwrap_or(json!(0)),
                "after_bytes_estimate": v.get("after_bytes_estimate").cloned().unwrap_or(json!(0)),
                "reclaimed_bytes_estimate": v.get("reclaimed_bytes_estimate").cloned().unwrap_or(json!(0)),
                "budget_bytes": v.get("budget_bytes").cloned().unwrap_or(json!(0)),
                "over_budget_bytes": v.get("over_budget_bytes").cloned().unwrap_or(json!(0)),
                "rotated_count": count_arr("rotated"),
                "compacted_count": count_arr("compacted"),
                "removed_count": count_arr("removed"),
                "permissions_hardened_count": count_arr("permissions_hardened"),
                "unmanaged_count": count_arr("unmanaged"),
                "errors": errs,
            })
        })
        .unwrap_or_else(|| json!({}));

    let mut joined = String::new();
    for item in incidents.iter().take(10) {
        joined.push_str(&val_str(item.get("logger")));
        joined.push(' ');
        joined.push_str(&val_str(item.get("template")));
        joined.push(' ');
        joined.push_str(&val_str(item.get("exception")));
        joined.push(' ');
    }
    let joined_low = joined.to_ascii_lowercase();
    let mut hints: Vec<Value> = Vec::new();
    if over_budget_bytes > 0 {
        hints.push(Value::String(
            "Run log maintenance; the direct log directory is over budget.".to_owned(),
        ));
    }
    if insecure_count > 0 {
        hints.push(Value::String(
            "Run log maintenance; managed evidence has non-private file modes.".to_owned(),
        ));
    }
    if ["storage", "postgres", "database", "sqlite"]
        .iter()
        .any(|t| joined_low.contains(t))
    {
        hints.push(Value::String(
            "Check storage-sidecar/PG health first; this report does not depend on either."
                .to_owned(),
        ));
    }
    if ["queue recovered", "shed", "logbudget"]
        .iter()
        .any(|t| joined_low.contains(t))
    {
        hints.push(Value::String(
            "A flood-control signal fired; fix the leading fingerprint, not the shed notices."
                .to_owned(),
        ));
    }
    if ["oom", "cgroup", "sigkill", "memory"]
        .iter()
        .any(|t| joined_low.contains(t))
    {
        hints.push(Value::String(
            "Correlate the timestamp with cgroup_pressure.log and worker restart state.".to_owned(),
        ));
    }
    if hints.is_empty() && !incidents.is_empty() {
        hints.push(Value::String(
            "Start with the highest-count/highest-level fingerprint and use its correlation ids for a narrow evidence lookup.".to_owned(),
        ));
    }
    hints.truncate(4);

    let mut report = json!({
        "schema_version": 1,
        "generated_at": utc_iso_from_f64(current),
        "scope": {
            "window_hours": hours,
            "selectors": Value::Object(selectors.clone()),
            "requesting_user_id": requesting_user_id.chars().take(128).collect::<String>(),
            "include_all_users": include_all_users,
            "max_output_bytes": max_output_bytes,
        },
        "summary": {
            "source": if used_managed {
                "managed_log_fallback"
            } else if used_legacy {
                "error_log_fallback"
            } else {
                "incident_journal"
            },
            "storage_independent": true,
            "bytes_scanned": scan.scanned,
            "physical_checkpoints": records,
            "occurrences": total_occurrences,
            "unique_fingerprints": unique_fingerprints,
            "returned_fingerprints": incidents.len(),
            "invalid_lines": invalid,
            "scan_truncated": scan.truncated,
            "scan_read_errors": scan.read_errors,
            "correlation_occurrences": if used_legacy || used_managed {
                Value::Null
            } else {
                json!({
                    "request_id": corr_occ[0],
                    "conversation_id": corr_occ[1],
                    "task_id": corr_occ[2],
                    "trace_id": corr_occ[3],
                })
            },
        },
        "incidents": incidents,
        "timeline": tl_out,
        "inventory": {
            "total_bytes": inv_total,
            "budget_bytes": budget_bytes,
            "over_budget_bytes": over_budget_bytes,
            "file_count": file_count,
            "largest_files": largest_files,
            "unmanaged_files": inv_unmanaged,
            "insecure_managed_count": insecure_count,
            "insecure_managed_files": inv_insecure,
        },
        "maintenance": maintenance_val,
        "policy": {
            "schema_version": 1,
            "stream_count": DIAG_POLICY_STREAMS.len(),
            "total_budget_bytes": budget_bytes,
        },
        "action_hints": hints,
        "evidence_paths": scan.paths,
        "truncated": false,
    });

    // Fit report under `max_output_bytes` mirroring `_fit_report`.
    let target_bytes = max_output_bytes.saturating_sub(64).max(1024);
    let encoded_len = |v: &Value| serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0);
    while encoded_len(&report) > target_bytes {
        report["truncated"] = Value::Bool(true);
        if report["timeline"]
            .as_array_mut()
            .is_some_and(|a| a.pop().is_some())
        {
            continue;
        }
        if report["inventory"]["unmanaged_files"]
            .as_array_mut()
            .is_some_and(|a| a.pop().is_some())
        {
            continue;
        }
        if report["inventory"]["insecure_managed_files"]
            .as_array_mut()
            .is_some_and(|a| a.pop().is_some())
        {
            continue;
        }
        if report["inventory"]["largest_files"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 5 && a.pop().is_some())
        {
            continue;
        }
        if report["maintenance"]
            .as_object()
            .is_some_and(|m| m.len() > 2)
        {
            let ob = report["maintenance"]
                .get("over_budget_bytes")
                .cloned()
                .unwrap_or(json!(0));
            report["maintenance"] = json!({"available": true, "over_budget_bytes": ob});
            continue;
        }
        let needs_trim = report["incidents"].as_array().is_some_and(|arr| {
            arr.iter().any(|item| {
                item.get("sample")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.chars().count() > 240)
            })
        });
        if needs_trim {
            if let Some(arr) = report["incidents"].as_array_mut() {
                for item in arr {
                    if let Some(s) = item.get("sample").and_then(Value::as_str) {
                        item["sample"] = Value::String(bound_diag_text(s, 240));
                    }
                }
            }
            continue;
        }
        if report["incidents"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 3 && a.pop().is_some())
        {
            continue;
        }
        if report["action_hints"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 2 && a.pop().is_some())
        {
            continue;
        }
        if report["incidents"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 1 && a.pop().is_some())
        {
            continue;
        }
        let first_inc: Vec<Value> = report["incidents"]
            .as_array()
            .map(|a| a.iter().take(1).cloned().collect())
            .unwrap_or_default();
        report = json!({
            "schema_version": 1,
            "generated_at": report["generated_at"],
            "summary": report["summary"],
            "incidents": first_inc,
            "truncated": true,
        });
        break;
    }
    let ret_len = report["incidents"].as_array().map(Vec::len).unwrap_or(0);
    if let Some(summary) = report.get_mut("summary").and_then(Value::as_object_mut) {
        summary.insert("returned_fingerprints".to_owned(), Value::from(ret_len));
    }
    let sz1 = encoded_len(&report);
    report["output_bytes"] = Value::from(sz1);
    let sz2 = encoded_len(&report);
    report["output_bytes"] = Value::from(sz2);
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnose_maintenance_rejects_symlink_fifo_and_oversized() {
        let log_dir = tempfile::tempdir().unwrap();
        let run = |data_dir: &Path| {
            diagnose_logs_native(
                log_dir.path(),
                data_dir,
                24.0,
                20,
                32 * 1024,
                &Map::new(),
                "1",
                true,
            )
            .unwrap()
        };

        let ok_dir = tempfile::tempdir().unwrap();
        let ok_file = ok_dir.path().join("log-maintenance-last.json");
        let valid_json = r#"{"timestamp":"2026-12-18T00:00:00Z","dry_run":true}"#;
        std::fs::write(&ok_file, valid_json).unwrap();
        let ok_report = run(ok_dir.path());
        assert_eq!(
            ok_report["maintenance"]["timestamp"],
            json!("2026-12-18T00:00:00Z")
        );

        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            let sym_dir = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(&ok_file, sym_dir.path().join("log-maintenance-last.json"))
                .unwrap();
            assert_eq!(run(sym_dir.path())["maintenance"], json!({}));

            let fifo_dir = tempfile::tempdir().unwrap();
            let fifo = fifo_dir.path().join("log-maintenance-last.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            let log_path = log_dir.path().to_path_buf();
            let data_path = fifo_dir.path().to_path_buf();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let report = diagnose_logs_native(
                    &log_path,
                    &data_path,
                    24.0,
                    20,
                    32 * 1024,
                    &Map::new(),
                    "1",
                    true,
                )
                .unwrap();
                let _ = tx.send(report);
            });
            match rx.recv_timeout(std::time::Duration::from_secs(1)) {
                Ok(report) => assert_eq!(report["maintenance"], json!({})),
                Err(_) => {
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(OFlags::NONBLOCK.bits() as i32)
                        .open(&fifo);
                    panic!("diagnose_logs_native blocked on FIFO");
                }
            }
        }

        let big_dir = tempfile::tempdir().unwrap();
        let mut buf = valid_json.as_bytes().to_vec();
        buf.resize(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1,
            b' ',
        );
        std::fs::write(big_dir.path().join("log-maintenance-last.json"), buf).unwrap();
        assert_eq!(run(big_dir.path())["maintenance"], json!({}));
    }

    #[test]
    fn diagnose_reads_managed_rust_streams_and_rolls_up_fingerprints() {
        let log_dir = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let now = chrono::Local::now();
        let manager_ts = now.format("%Y-%m-%d %H:%M:%S,%3f");
        let now_secs = now.timestamp();
        let now_utc = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let manager = format!(
            "{manager_ts} WARNING [server_manager] Build runtime generation: still running (8s elapsed, 2002s remaining).\n\
             {manager_ts} WARNING [server_manager] Build runtime generation: still running (37s elapsed, 1973s remaining).\n"
        );
        std::fs::write(log_dir.path().join("server-manager.log"), manager).unwrap();

        let console = format!(
            "ts={now_secs} level=WARN event=server.timer_recovery report=\"service=tofu-server\"\n\
             tofu-engine serve: attempt 33e46ecb-8503-454b-974e-7826d7e826e0 settled with error kind=quota detail=insufficient_quota\n\
             {{\"level\":\"error\",\"message\":\"operation=turn.create_pair code=turn_in_progress retryable=false message=turn_in_progress\",\"source\":\"tofu-db\",\"target\":\"request_error\",\"timestamp\":\"{now_utc}\"}}\n"
        );
        std::fs::write(log_dir.path().join("server-console.log"), console).unwrap();

        let native = format!(
            "{{\"level\":\"error\",\"message\":\"operation=turn.create_pair code=turn_in_progress retryable=false message=turn_in_progress\",\"source\":\"tofu-db\",\"target\":\"request_error\",\"timestamp\":\"{now_utc}\"}}\n\
             {{\"level\":\"info\",\"message\":\"step=published source=derive publication=1288 installed=1288\",\"source\":\"tofu-db\",\"target\":\"catalog_locations\",\"timestamp\":\"{now_utc}\"}}\n\
             {now_utc} ERROR [native_storage_host] SQLite writer rollback failed; exiting for a supervised restart\n"
        );
        std::fs::write(log_dir.path().join("native-storage-host.log"), native).unwrap();

        let report = diagnose_logs_native(
            log_dir.path(),
            data_dir.path(),
            24.0,
            20,
            64 * 1024,
            &Map::new(),
            "1",
            true,
        )
        .unwrap();
        assert_eq!(report["summary"]["source"], "managed_log_fallback");
        assert!(
            report["summary"]["unique_fingerprints"].as_u64().unwrap() >= 4,
            "{report}"
        );
        let incidents = report["incidents"].as_array().unwrap();
        assert!(!incidents.is_empty());
        let logger_of = |logger: &str| {
            incidents
                .iter()
                .find(|item| item["logger"] == logger)
                .unwrap_or_else(|| panic!("missing logger {logger} in {incidents:?}"))
        };
        let manager_item = logger_of("server_manager");
        assert_eq!(manager_item["level"], "WARNING");
        assert_eq!(manager_item["count"], 2);
        assert!(manager_item["fingerprint"].as_str().unwrap().len() == 16);
        let engine_item = logger_of("request_error");
        assert_eq!(engine_item["level"], "ERROR");
        let native_item = logger_of("native_storage_host");
        assert_eq!(native_item["level"], "ERROR");
        assert!(logger_of("catalog_locations")["level"] == "INFO");
        assert!(report["inventory"]["largest_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["family"] == "native_storage_host"));
    }

    #[test]
    fn diagnose_ranks_manager_relayed_engine_and_server_errors_above_info() {
        let log_dir = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let now = chrono::Local::now();
        let ts = now.format("%Y-%m-%d %H:%M:%S,%3f");
        let epoch = now.timestamp();
        let console = format!(
            "{ts} INFO [tofu-engine] tofu-engine serve: attempt 1b066754-e178-4f02-8293-908f24c49674 settled with error owner=1 conversation_id=mxwrpfi9t6o21w turn_id=dc627a91-c2f7-4529-94a8-8b98072b10e9 kind=internal detail=unsupported engine replay metadata\n\
             {ts} INFO [tofu-server] ts={epoch} level=ERROR event=http.request_error request_id=req-1 method=POST route=/api/v4/translate status=502 error_code=bad_gateway\n\
             {ts} INFO [tofu-engine] tofu-engine serve: event=worker.settled owner=1 target_state=completed\n"
        );
        std::fs::write(log_dir.path().join("server-console.log"), console).unwrap();

        let report = diagnose_logs_native(
            log_dir.path(),
            data_dir.path(),
            24.0,
            20,
            64 * 1024,
            &Map::new(),
            "1",
            true,
        )
        .unwrap();
        let incidents = report["incidents"].as_array().unwrap();
        let engine_err = incidents
            .iter()
            .find(|item| {
                item["logger"] == "tofu-engine"
                    && item["sample"]
                        .as_str()
                        .unwrap_or("")
                        .contains("settled with error")
            })
            .unwrap_or_else(|| panic!("missing engine error in {incidents:?}"));
        assert_eq!(engine_err["level"], "ERROR");
        let server_err = incidents
            .iter()
            .find(|item| item["logger"] == "http")
            .unwrap_or_else(|| panic!("missing server error in {incidents:?}"));
        assert_eq!(server_err["level"], "ERROR");
    }

    #[test]
    fn diagnose_stale_journal_budget_fallback_finds_live_streams() {
        let log_dir = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let now_utc = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let stale_line =
            json!({"timestamp": "2000-01-01T12:00:00+00:00", "fingerprint": "stale", "level": "ERROR"})
                .to_string();
        let mut stale = Vec::new();
        while stale.len() <= 8 * 1024 * 1024 + 1024 {
            stale.extend_from_slice(stale_line.as_bytes());
            stale.push(b'\n');
        }
        std::fs::write(log_dir.path().join("incident.jsonl"), &stale).unwrap();
        let live = format!(
            "{{\"level\":\"error\",\"message\":\"Storage request 7 failed\",\"source\":\"tofu-db\",\"target\":\"request_error\",\"timestamp\":\"{now_utc}\"}}\n"
        );
        std::fs::write(log_dir.path().join("native-storage-host.log"), &live).unwrap();

        let report = diagnose_logs_native(
            log_dir.path(),
            data_dir.path(),
            24.0,
            20,
            64 * 1024,
            &Map::new(),
            "1",
            true,
        )
        .unwrap();
        assert_eq!(
            report["summary"]["source"], "managed_log_fallback",
            "{report}"
        );
        assert_eq!(report["summary"]["physical_checkpoints"], 1);
        assert_eq!(report["summary"]["scan_truncated"], true);
        assert_eq!(report["summary"]["invalid_lines"], 0);
        assert!(
            report["summary"]["bytes_scanned"].as_u64().unwrap() > 8 * 1024 * 1024,
            "{report}"
        );
        let incidents = report["incidents"].as_array().unwrap();
        assert_eq!(incidents.len(), 1, "{report}");
        assert_eq!(incidents[0]["logger"], "request_error");
        assert_eq!(incidents[0]["level"], "ERROR");

        // A fully scanned journal with no omissions keeps the truncation flag
        // honest (false) while still reporting the live stream.
        let small_dir = tempfile::tempdir().unwrap();
        std::fs::write(small_dir.path().join("incident.jsonl"), &stale_line).unwrap();
        std::fs::write(small_dir.path().join("native-storage-host.log"), &live).unwrap();
        let small = diagnose_logs_native(
            small_dir.path(),
            data_dir.path(),
            24.0,
            20,
            64 * 1024,
            &Map::new(),
            "1",
            true,
        )
        .unwrap();
        assert_eq!(small["summary"]["source"], "managed_log_fallback");
        assert_eq!(small["summary"]["scan_truncated"], false);
        assert_eq!(small["incidents"].as_array().unwrap().len(), 1);
    }
}
