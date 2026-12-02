//! Storage capability discovery, Linux mountinfo classification, and conservative adaptive planner.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use fs2::FileExt;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::codecs::{canonical_json_ascii, sha256_hex};
use crate::rpc::{RpcError, RpcResult};

const NETWORK_FS: &[&str] = &[
    "9p",
    "afs",
    "beegfs",
    "bgfuse",
    "ceph",
    "cifs",
    "davfs",
    "davfs2",
    "gfs2",
    "glusterfs",
    "gpfs",
    "lustre",
    "ncpfs",
    "nfs",
    "nfs4",
    "ocfs2",
    "smb",
    "smb2",
    "smb3",
    "sshfs",
];
const LOCAL_BLOCK_FS: &[&str] = &[
    "apfs", "bcachefs", "btrfs", "exfat", "ext2", "ext3", "ext4", "f2fs", "hfs", "hfsplus", "jfs",
    "nilfs2", "ntfs", "ntfs3", "reiserfs", "ufs", "vfat", "xfs", "zfs",
];
const MEMORY_FS: &[&str] = &["ramfs", "tmpfs"];
const OVERLAY_FS: &[&str] = &["aufs", "overlay", "overlayfs"];

fn decode_mount_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

pub fn classify_filesystem(fs_type: &str) -> (&'static str, &'static str) {
    let norm = fs_type.to_lowercase();
    if NETWORK_FS.contains(&norm.as_str())
        || norm.starts_with("fuse.beegfs")
        || norm.starts_with("fuse.bgfuse")
        || norm.starts_with("fuse.ceph")
        || norm.starts_with("fuse.glusterfs")
        || norm.starts_with("fuse.sshfs")
    {
        return ("network-filesystem", "unknown");
    }
    if MEMORY_FS.contains(&norm.as_str()) {
        return ("memory-filesystem", "ephemeral");
    }
    if OVERLAY_FS.contains(&norm.as_str()) {
        return ("container-overlay", "unknown");
    }
    if LOCAL_BLOCK_FS.contains(&norm.as_str()) {
        return ("local-block", "persistent");
    }
    if norm.starts_with("fuse") {
        return ("userspace-filesystem", "unknown");
    }
    ("unknown", "unknown")
}

pub fn op_describe_mount(payload: &Value) -> RpcResult<Value> {
    let resolved = payload
        .get("resolved_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let hint = payload.get("persistence_hint");
    if let Some(h) = hint {
        if !h.is_null() {
            let Some(hs) = h.as_str() else {
                return Err(RpcError::value(
                    "persistence_hint must be persistent, ephemeral, or unknown",
                ));
            };
            if !matches!(hs, "persistent" | "ephemeral" | "unknown") {
                return Err(RpcError::value(
                    "persistence_hint must be persistent, ephemeral, or unknown",
                ));
            }
        }
    }
    let mountinfo_text: String = match payload.get("mountinfo_text") {
        Some(Value::String(s)) => s.clone(),
        _ => fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
    };

    let mut best_mount = String::new();
    let mut best_fs = String::new();
    for line in mountinfo_text.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let mount_fields: Vec<&str> = before.split_whitespace().collect();
        let fs_fields: Vec<&str> = after.split_whitespace().collect();
        if mount_fields.len() < 5 || fs_fields.is_empty() {
            continue;
        }
        let mount_point = decode_mount_path(mount_fields[4]);
        let trimmed = mount_point.trim_end_matches('/');
        let normalized_mount = if trimmed.is_empty() { "/" } else { trimmed };
        let prefix = format!("{}/", normalized_mount.trim_end_matches('/'));
        if !(resolved == normalized_mount || resolved.starts_with(&prefix)) {
            continue;
        }
        if normalized_mount.len() >= best_mount.len() {
            best_mount = normalized_mount.to_owned();
            best_fs = fs_fields[0].to_owned();
        }
    }

    let (storage_class, mut persistence) = classify_filesystem(&best_fs);
    if persistence != "ephemeral" {
        if let Some(ephem_roots) = payload.get("ephemeral_roots").and_then(Value::as_array) {
            let resolved_p = Path::new(resolved);
            for root_val in ephem_roots {
                if let Some(rs) = root_val.as_str() {
                    if !rs.is_empty() {
                        let rp = Path::new(rs);
                        if resolved_p == rp || resolved_p.starts_with(rp) {
                            persistence = "ephemeral";
                            break;
                        }
                    }
                }
            }
        }
    }
    if let Some(hs) = hint.and_then(Value::as_str) {
        persistence = match hs {
            "persistent" => "persistent",
            "ephemeral" => "ephemeral",
            _ => "unknown",
        };
    }

    Ok(json!({
        "filesystem_type": if best_fs.is_empty() { "unknown" } else { best_fs.as_str() },
        "mount_point": best_mount,
        "storage_class": storage_class,
        "persistence": persistence,
    }))
}

fn errno_limitation(stage: &str, err: &std::io::Error) -> String {
    if let Some(code) = err.raw_os_error() {
        let name = match code {
            1 => "eperm",
            2 => "enoent",
            5 => "eio",
            9 => "ebadf",
            11 => "eagain",
            13 => "eacces",
            17 => "eexist",
            20 => "enotdir",
            21 => "eisdir",
            22 => "einval",
            28 => "enospc",
            30 => "erofs",
            38 => "enosys",
            95 => "eopnotsupp",
            _ => "",
        };
        if !name.is_empty() {
            return format!("{stage}:{name}");
        }
        return format!("{stage}:errno_{code}");
    }
    format!("{stage}:oserror")
}

/// Runs file creation (0600) + fsync + atomic replace + directory fsync + flock exclusion probe.
pub fn op_probe_primitives(payload: &Value) -> RpcResult<Value> {
    let dir_str = payload
        .get("directory")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("directory is required"))?;
    let dir = Path::new(dir_str);
    let stem = payload
        .get("stem")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!(".tofu-storage-capability-{}", Uuid::new_v4().simple()));

    let source = dir.join(format!("{stem}.new"));
    let target = dir.join(format!("{stem}.ready"));
    let lock_path = dir.join(format!("{stem}.lock"));

    let mut limitations: Vec<String> = Vec::new();
    let mut writable = false;
    let mut private_files = false;
    let mut file_fsync = false;
    let directory_fsync;
    let mut atomic_replace = false;
    let mut exclusive_lock = false;
    let mut latency_ms: Option<f64> = None;

    let started = Instant::now();
    // Deterministic 4096-byte non-zero probe payload seeded by stem UUID.
    let mut payload_bytes = vec![0u8; 4096];
    for (i, b) in payload_bytes.iter_mut().enumerate() {
        *b = (stem.as_bytes()[i % stem.len()]) ^ ((i & 0xff) as u8);
    }

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&source)
    {
        Ok(mut f) => match f.write_all(&payload_bytes) {
            Ok(()) => {
                writable = true;
                match f.sync_all() {
                    Ok(()) => {
                        file_fsync = true;
                        drop(f);
                        match fs::metadata(&source) {
                            Ok(meta) => {
                                private_files = (meta.permissions().mode() & 0o077) == 0;
                                if !private_files {
                                    limitations.push("private_files:mode_too_broad".into());
                                }
                                latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                            }
                            Err(e) => limitations.push(errno_limitation("file_fsync", &e)),
                        }
                    }
                    Err(e) => limitations.push(errno_limitation("file_fsync", &e)),
                }
            }
            Err(e) => limitations.push(errno_limitation("file_fsync", &e)),
        },
        Err(e) => limitations.push(errno_limitation("file_fsync", &e)),
    }

    if file_fsync {
        match fs::rename(&source, &target) {
            Ok(()) => match fs::read(&target) {
                Ok(read_back) if read_back == payload_bytes => atomic_replace = true,
                Ok(_) => limitations.push("atomic_replace:content_mismatch".into()),
                Err(e) => limitations.push(errno_limitation("atomic_replace", &e)),
            },
            Err(e) => limitations.push(errno_limitation("atomic_replace", &e)),
        }
    }

    match File::open(dir).and_then(|d| d.sync_all()) {
        Ok(()) => directory_fsync = "supported",
        Err(e) => {
            directory_fsync = "unsupported";
            limitations.push(errno_limitation("directory_fsync", &e));
        }
    }

    let lock_probe: std::io::Result<bool> = (|| {
        let mut owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        owner.write_all(&[0u8])?;
        owner.flush()?;
        owner.seek(SeekFrom::Start(0))?;
        let contender = OpenOptions::new().read(true).write(true).open(&lock_path)?;
        owner.try_lock_exclusive()?;
        let excluded = match contender.try_lock_exclusive() {
            Ok(()) => {
                let _ = fs2::FileExt::unlock(&contender);
                false
            }
            Err(_) => true,
        };
        let _ = fs2::FileExt::unlock(&owner);
        Ok(excluded)
    })();
    match lock_probe {
        Ok(true) => exclusive_lock = true,
        Ok(false) => limitations.push("exclusive_lock:not_enforced".into()),
        Err(e) => limitations.push(errno_limitation("exclusive_lock", &e)),
    }

    for p in [&source, &target, &lock_path] {
        if p.exists() && fs::remove_file(p).is_err() {
            limitations.push("cleanup:failed".into());
            writable = false;
        }
    }

    let _ = PathBuf::new();
    let mut deduped: Vec<String> = Vec::new();
    for item in limitations {
        if !deduped.contains(&item) {
            deduped.push(item);
        }
    }

    Ok(json!({
        "stem": stem,
        "writable": writable,
        "private_files": private_files,
        "file_fsync": file_fsync,
        "directory_fsync": directory_fsync,
        "atomic_replace": atomic_replace,
        "exclusive_lock": exclusive_lock,
        "latency_ms": latency_ms,
        "limitations": deduped,
    }))
}

fn front_primitives_ready(rep: &Value) -> bool {
    let sc = rep
        .get("storage_class")
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(
        sc,
        "local-block" | "container-overlay" | "memory-filesystem"
    ) && rep.get("writable") == Some(&Value::Bool(true))
        && rep.get("private_files") == Some(&Value::Bool(true))
        && rep.get("file_fsync") == Some(&Value::Bool(true))
        && rep.get("directory_fsync").and_then(Value::as_str) == Some("supported")
        && rep.get("atomic_replace") == Some(&Value::Bool(true))
        && rep.get("exclusive_lock") == Some(&Value::Bool(true))
        && rep.get("sqlite_wal_recovery") == Some(&Value::Bool(true))
}

fn local_authority_ready(rep: &Value) -> bool {
    rep.get("storage_class").and_then(Value::as_str) == Some("local-block")
        && rep.get("persistence").and_then(Value::as_str) == Some("persistent")
        && rep.get("writable") == Some(&Value::Bool(true))
        && rep.get("private_files") == Some(&Value::Bool(true))
        && rep.get("file_fsync") == Some(&Value::Bool(true))
        && rep.get("directory_fsync").and_then(Value::as_str) == Some("supported")
        && rep.get("atomic_replace") == Some(&Value::Bool(true))
        && rep.get("exclusive_lock") == Some(&Value::Bool(true))
        && rep.get("sqlite_wal_recovery") == Some(&Value::Bool(true))
}

pub fn op_plan_storage(payload: &Value) -> RpcResult<Value> {
    let backend = payload
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !matches!(backend.as_str(), "sqlite" | "postgres" | "tofudb") {
        return Err(RpcError::value(
            "backend must be sqlite, postgres, or tofudb",
        ));
    }
    let min_speedup = payload
        .get("minimum_speedup")
        .and_then(Value::as_f64)
        .unwrap_or(3.0);
    if !min_speedup.is_finite() || min_speedup < 1.0 {
        return Err(RpcError::value("minimum_speedup must be at least 1.0"));
    }
    let measured_val = payload.get("measured_speedup").unwrap_or(&Value::Null);
    let measured: Option<f64> = if measured_val.is_null() {
        None
    } else {
        let Some(v) = measured_val.as_f64() else {
            return Err(RpcError::value(
                "measured_speedup must be finite and non-negative",
            ));
        };
        if !v.is_finite() || v < 0.0 {
            return Err(RpcError::value(
                "measured_speedup must be finite and non-negative",
            ));
        }
        Some(v)
    };
    let consent = payload
        .get("bounded_rpo_consent")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if backend == "postgres" {
        return Ok(json!({
            "strategy": "client-server",
            "recommended_strategy": "client-server",
            "decision": "automatic",
            "reason_code": "external_authority",
            "reason": "The database server owns filesystem durability; this process uses the client-server adapter.",
            "durability_contract": "server-acknowledged-durable-commit",
            "user_action_required": false,
            "evidence": [],
        }));
    }
    let authority = payload
        .get("authority")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            RpcError::value("SQLite planning requires an authority capability report")
        })?;

    let auth_class = authority
        .get("storage_class")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let auth_wal = authority
        .get("sqlite_wal_recovery")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let direct_evidence = vec![
        format!("authority_class={auth_class}"),
        format!("authority_wal_recovery={auth_wal}"),
    ];
    let shared_rec = if matches!(auth_class, "network-filesystem" | "userspace-filesystem") {
        "client-server"
    } else {
        "sqlite-direct"
    };

    let candidate = payload.get("candidate").filter(|v| v.is_object());
    let Some(cand) = candidate else {
        if local_authority_ready(authority) {
            return Ok(json!({
                "strategy": "sqlite-direct",
                "recommended_strategy": "sqlite-direct",
                "decision": "automatic",
                "reason_code": "local_authority_ready",
                "reason": "The current path passed every local SQLite durability probe.",
                "durability_contract": "authority-fsync-before-ack",
                "user_action_required": false,
                "evidence": direct_evidence,
            }));
        }
        return Ok(json!({
            "strategy": "sqlite-direct",
            "recommended_strategy": shared_rec,
            "decision": "observe",
            "reason_code": "no_safe_local_candidate",
            "reason": "No verified local candidate is available; keep the existing authority and surface its failed capabilities.",
            "durability_contract": "authority-fsync-before-ack",
            "user_action_required": false,
            "evidence": direct_evidence,
        }));
    };

    let cand_class = cand
        .get("storage_class")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let cand_pers = cand
        .get("persistence")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let measured_label = payload
        .get("measured_speedup_repr")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| match measured {
            None => "None".into(),
            Some(v) => format!("{v}"),
        });
    let mut cand_evidence = direct_evidence;
    cand_evidence.push(format!("candidate_class={cand_class}"));
    cand_evidence.push(format!("candidate_persistence={cand_pers}"));
    cand_evidence.push(format!("measured_speedup={measured_label}"));

    if !front_primitives_ready(cand) {
        return Ok(json!({
            "strategy": "sqlite-direct",
            "recommended_strategy": shared_rec,
            "decision": "blocked",
            "reason_code": "candidate_capabilities_failed",
            "reason": "The candidate did not prove local fsync, atomic replace, exclusive locking, private files, and SQLite WAL recovery.",
            "durability_contract": "authority-fsync-before-ack",
            "user_action_required": false,
            "evidence": cand_evidence,
        }));
    }
    let Some(speedup) = measured else {
        return Ok(json!({
            "strategy": "sqlite-direct",
            "recommended_strategy": "sqlite-direct",
            "decision": "observe",
            "reason_code": "benchmark_required",
            "reason": "The candidate is capable, but no measured commit-latency win exists.",
            "durability_contract": "authority-fsync-before-ack",
            "user_action_required": false,
            "evidence": cand_evidence,
        }));
    };
    if speedup < min_speedup {
        return Ok(json!({
            "strategy": "sqlite-direct",
            "recommended_strategy": "sqlite-direct",
            "decision": "automatic",
            "reason_code": "insufficient_measured_win",
            "reason": "The candidate is safe but not fast enough to justify relocation.",
            "durability_contract": "authority-fsync-before-ack",
            "user_action_required": false,
            "evidence": cand_evidence,
        }));
    }
    if !consent {
        return Ok(json!({
            "strategy": "sqlite-direct",
            "recommended_strategy": "sqlite-local-front",
            "decision": "consent-required",
            "reason_code": "durability_change_requires_consent",
            "reason": "The local front is verified and faster, but device loss can forfeit its unshipped tail; a writable path is not consent.",
            "durability_contract": "authority-fsync-before-ack",
            "user_action_required": true,
            "evidence": cand_evidence,
        }));
    }
    Ok(json!({
        "strategy": "sqlite-local-front",
        "recommended_strategy": "sqlite-local-front",
        "decision": "automatic-after-consent",
        "reason_code": "verified_local_front",
        "reason": "The candidate passed every probe and exceeded the measured speedup gate.",
        "durability_contract": "bounded-rpo-local-ack-with-durable-shadow",
        "user_action_required": false,
        "evidence": cand_evidence,
    }))
}

pub fn op_report_digest(payload: &Value) -> RpcResult<Value> {
    let report = payload.get("report").unwrap_or(&Value::Null);
    let encoded = canonical_json_ascii(report)?;
    Ok(Value::String(sha256_hex(encoded.as_bytes())))
}

#[allow(dead_code)]
fn _touch_read(_: &mut dyn Read) {}
