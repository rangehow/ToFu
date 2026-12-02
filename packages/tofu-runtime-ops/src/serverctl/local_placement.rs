//! Pure-Rust implementation of `serverctl_pkg/local_placement.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    bool_field, ensure_private_dir_strict, expanduser, fnmatch_case, i64_field, is_private_dir,
    is_within, nearest_existing, opt_str_field, payload_uid, resolve_non_strict, sha256_bytes,
    str_field, str_map_field, str_vec_field, unix_now_ns,
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub const OP_NAMES: &[&str] = &[
    "serverctl_lp_source_timestamp_is_stable",
    "serverctl_lp_classify_filesystem",
    "serverctl_lp_read_mountinfo",
    "serverctl_lp_describe_volume",
    "serverctl_lp_measure_lookup_latency",
    "serverctl_lp_placement_mode",
    "serverctl_lp_candidate_roots",
    "serverctl_lp_workspace_namespace",
    "serverctl_lp_ensure_private_directory",
    "serverctl_lp_reserve_bytes",
    "serverctl_lp_has_free_inodes",
    "serverctl_lp_has_free_space",
    "serverctl_lp_age_cleaned",
    "serverctl_lp_scratch_disk",
    "serverctl_lp_choose_phase1",
    "serverctl_lp_choose_phase2",
    "serverctl_lp_as_status",
];

pub const PURPOSE_RUNTIME: &str = "runtime-replica";
pub const PURPOSE_NATIVE_BUILD: &str = "native-build";
pub const PURPOSE_WORKSPACES: &str = "task-workspaces";
pub const PURPOSE_LANES: &str = "agent-lanes";
pub const PURPOSE_INDEXES: &str = "reconstructible-indexes";
pub const PURPOSE_NATIVE_AUTHORITY: &str = "native-authority";

const MIN_SPEEDUP: f64 = 3.0;
const SLOW_LOOKUP_US: f64 = 50.0;
const GIB: i64 = 1024 * 1024 * 1024;
const RESERVE_FLOOR_BYTES: i64 = 2 * GIB;
const RESERVE_CEILING_BYTES: i64 = 8 * GIB;
const LATENCY_SAMPLES: usize = 24;

const OFF_VALUES: &[&str] = &["0", "false", "no", "off", "disabled"];
const ON_VALUES: &[&str] = &["1", "true", "yes", "on", "enabled", "force"];

const NETWORK_FILESYSTEMS: &[&str] = &[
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
const NETWORK_FUSE_PREFIXES: &[&str] = &[
    "fuse.beegfs",
    "fuse.bgfuse",
    "fuse.ceph",
    "fuse.glusterfs",
    "fuse.sshfs",
];
const LOCAL_BLOCK_FILESYSTEMS: &[&str] = &[
    "apfs", "bcachefs", "btrfs", "exfat", "ext2", "ext3", "ext4", "f2fs", "hfs", "hfsplus", "jfs",
    "nilfs2", "ntfs", "ntfs3", "reiserfs", "ufs", "vfat", "xfs", "zfs",
];
const MEMORY_FILESYSTEMS: &[&str] = &["ramfs", "tmpfs"];
const OVERLAY_FILESYSTEMS: &[&str] = &["aufs", "overlay", "overlayfs"];

const AGE_CLEANED_ROOTS: &[&str] = &["/var/tmp"];
const TMPFILES_DIRECTORIES: &[&str] = &[
    "/etc/tmpfiles.d",
    "/run/tmpfiles.d",
    "/usr/local/lib/tmpfiles.d",
    "/usr/lib/tmpfiles.d",
    "/lib/tmpfiles.d",
];
const CRON_AGE_CLEANERS: &[&str] = &["tmpreaper", "tmpwatch"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub filesystem_type: String,
    pub mount_point: String,
    pub storage_class: String,
    pub persistence: String,
    pub executable: bool,
    pub device: String,
}

impl Default for Volume {
    fn default() -> Self {
        Self {
            filesystem_type: "unknown".to_owned(),
            mount_point: String::new(),
            storage_class: "unknown".to_owned(),
            persistence: "unknown".to_owned(),
            executable: true,
            device: String::new(),
        }
    }
}

impl Volume {
    pub fn to_json(&self) -> Value {
        json!({
            "filesystem_type": self.filesystem_type,
            "mount_point": self.mount_point,
            "storage_class": self.storage_class,
            "persistence": self.persistence,
            "executable": self.executable,
            "device": self.device,
        })
    }

    pub fn from_json(v: &Value) -> Self {
        Self {
            filesystem_type: opt_str_field(v, "filesystem_type")
                .unwrap_or("unknown")
                .to_owned(),
            mount_point: opt_str_field(v, "mount_point").unwrap_or("").to_owned(),
            storage_class: opt_str_field(v, "storage_class")
                .unwrap_or("unknown")
                .to_owned(),
            persistence: opt_str_field(v, "persistence")
                .unwrap_or("unknown")
                .to_owned(),
            executable: bool_field(v, "executable", true),
            device: opt_str_field(v, "device").unwrap_or("").to_owned(),
        }
    }
}

fn root_leaf(purpose: &str) -> OpsResult<&'static str> {
    match purpose {
        PURPOSE_RUNTIME => Ok("runtime-replicas"),
        PURPOSE_NATIVE_BUILD => Ok("native-builds"),
        PURPOSE_WORKSPACES => Ok("workspaces"),
        PURPOSE_LANES => Ok("lanes"),
        PURPOSE_INDEXES => Ok("indexes"),
        PURPOSE_NATIVE_AUTHORITY => Ok("native-authority"),
        _ => Err(OpsError::value_error(format!(
            "unknown placement purpose: {purpose}"
        ))),
    }
}

fn is_durable_purpose(purpose: &str) -> bool {
    matches!(
        purpose,
        PURPOSE_WORKSPACES | PURPOSE_LANES | PURPOSE_NATIVE_AUTHORITY
    )
}

fn is_unreconstructible_purpose(purpose: &str) -> bool {
    purpose == PURPOSE_NATIVE_AUTHORITY
}

fn is_temporary_disk_purpose(purpose: &str) -> bool {
    root_leaf(purpose).is_ok() && !is_unreconstructible_purpose(purpose)
}

fn is_remote_class(cls: &str) -> bool {
    matches!(cls, "network-filesystem" | "userspace-filesystem")
}

fn is_local_class(cls: &str) -> bool {
    matches!(cls, "local-block" | "container-overlay")
}

fn decode_mount_path(raw: &str) -> String {
    raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

pub fn classify_filesystem(filesystem_type: &str) -> &'static str {
    let norm = filesystem_type.to_ascii_lowercase();
    if NETWORK_FILESYSTEMS.contains(&norm.as_str())
        || NETWORK_FUSE_PREFIXES
            .iter()
            .any(|pfx| norm.starts_with(pfx))
    {
        return "network-filesystem";
    }
    if MEMORY_FILESYSTEMS.contains(&norm.as_str()) {
        return "memory-filesystem";
    }
    if OVERLAY_FILESYSTEMS.contains(&norm.as_str()) {
        return "container-overlay";
    }
    if LOCAL_BLOCK_FILESYSTEMS.contains(&norm.as_str()) {
        return "local-block";
    }
    if norm.starts_with("fuse") {
        return "userspace-filesystem";
    }
    "unknown"
}

pub fn read_mountinfo() -> String {
    fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
}

pub fn describe_volume(
    path: &str,
    mountinfo_text: Option<&str>,
    ephemeral_roots: &[String],
) -> Volume {
    let resolved = resolve_non_strict(&expanduser(path, None))
        .to_string_lossy()
        .into_owned();
    let owned_text;
    let text = match mountinfo_text {
        Some(t) => t,
        None => {
            owned_text = read_mountinfo();
            &owned_text
        }
    };
    let mut best_mount = String::new();
    let mut best_fs = String::new();
    let mut best_options: Vec<String> = Vec::new();
    let mut best_device = String::new();

    for line in text.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let mount_fields: Vec<&str> = before.split_whitespace().collect();
        let fs_fields: Vec<&str> = after.split_whitespace().collect();
        if mount_fields.len() < 5 || fs_fields.is_empty() {
            continue;
        }
        let decoded = decode_mount_path(mount_fields[4]);
        let trimmed = decoded.trim_end_matches('/');
        let mount_point = if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        };
        if is_within(&resolved, &mount_point) && mount_point.len() >= best_mount.len() {
            best_mount = mount_point;
            best_fs = fs_fields[0].to_owned();
            best_options = mount_fields
                .get(5)
                .map(|opts| opts.split(',').map(ToOwned::to_owned).collect())
                .unwrap_or_default();
            best_device = mount_fields[2].to_owned();
        }
    }

    let storage_class = classify_filesystem(&best_fs);
    let mut persistence = match storage_class {
        "local-block" => "persistent",
        "memory-filesystem" => "ephemeral",
        _ => "unknown",
    };
    if persistence != "ephemeral"
        && ephemeral_roots
            .iter()
            .any(|root| is_within(&resolved, root))
    {
        persistence = "ephemeral";
    }
    Volume {
        filesystem_type: if best_fs.is_empty() {
            "unknown".to_owned()
        } else {
            best_fs
        },
        mount_point: best_mount,
        storage_class: storage_class.to_owned(),
        persistence: persistence.to_owned(),
        executable: !best_options.iter().any(|o| o == "noexec"),
        device: best_device,
    }
}

pub fn measure_lookup_latency(directory: &str, samples: usize) -> Option<f64> {
    let dir = Path::new(directory);
    if !dir.is_dir() {
        return None;
    }
    let count = samples.max(3);
    let mut timings = Vec::with_capacity(count);
    let pid = std::process::id();
    let seed = unix_now_ns() as u64;
    for i in 0..count {
        let token = sha256_bytes(format!("{pid}:{seed}:{i}").as_bytes());
        let probe = dir.join(format!(".tofu-latency-{}", &token[..32]));
        let started = Instant::now();
        match fs::metadata(&probe) {
            Ok(_) => return None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        timings.push(started.elapsed().as_secs_f64());
    }
    timings.sort_by(|a, b| a.total_cmp(b));
    Some(timings[timings.len() / 2] * 1e6)
}

pub fn placement_mode(purpose: &str, env_value: Option<&str>) -> OpsResult<&'static str> {
    let default_mode = match purpose {
        PURPOSE_RUNTIME | PURPOSE_NATIVE_BUILD | PURPOSE_INDEXES | PURPOSE_NATIVE_AUTHORITY => {
            "auto"
        }
        PURPOSE_WORKSPACES | PURPOSE_LANES => "on",
        _ => {
            return Err(OpsError::key_error(format!(
                "unknown placement purpose: {purpose}"
            )))
        }
    };
    if matches!(purpose, PURPOSE_WORKSPACES | PURPOSE_LANES) {
        return Ok(default_mode);
    }
    let val = env_value.unwrap_or("").trim().to_ascii_lowercase();
    if OFF_VALUES.contains(&val.as_str()) {
        return Ok("off");
    }
    if ON_VALUES.contains(&val.as_str()) {
        return Ok("on");
    }
    if val == "auto" {
        return Ok("auto");
    }
    Ok(default_mode)
}

fn resolve_home(
    environ: &BTreeMap<String, String>,
    fallback_home: Option<&str>,
) -> Option<PathBuf> {
    let mut home = environ
        .get("HOME")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if home.is_empty() {
        home = fallback_home
            .map(|s| s.trim().to_owned())
            .or_else(|| std::env::var("HOME").ok())
            .unwrap_or_default();
    }
    if home.is_empty() || !Path::new(&home).is_absolute() {
        return None;
    }
    let resolved = resolve_non_strict(Path::new(&home));
    if resolved == Path::new("/") {
        return None;
    }
    Some(PathBuf::from(home))
}

fn resolve_xdg(
    environ: &BTreeMap<String, String>,
    fallback_home: Option<&str>,
    name: &str,
    fallback: &[&str],
) -> Option<PathBuf> {
    let configured = environ.get(name).map(|s| s.trim()).unwrap_or("");
    if !configured.is_empty() && Path::new(configured).is_absolute() {
        return Some(PathBuf::from(configured));
    }
    let mut base = resolve_home(environ, fallback_home)?;
    for part in fallback {
        base.push(part);
    }
    Some(base)
}

fn temporary_candidate(purpose: &str, temporary_root: &str, uid: u32) -> OpsResult<PathBuf> {
    let leaf = root_leaf(purpose)?;
    Ok(Path::new(temporary_root).join(format!("tofu-{uid}-{leaf}")))
}

fn candidate_roots(
    purpose: &str,
    environ: &BTreeMap<String, String>,
    temporary_root: &str,
    uid: u32,
    fallback_home: Option<&str>,
) -> OpsResult<Vec<String>> {
    let leaf = root_leaf(purpose)?;
    if let Some(explicit) = environ.get("TOFU_LOCAL_DIR").map(|s| s.trim()) {
        if !explicit.is_empty() {
            let expanded = expanduser(explicit, fallback_home);
            return Ok(vec![expanded.join(leaf).to_string_lossy().into_owned()]);
        }
    }
    let (name, fallback): (&str, &[&str]) = if !is_durable_purpose(purpose) {
        ("XDG_CACHE_HOME", &[".cache"])
    } else {
        ("XDG_STATE_HOME", &[".local", "state"])
    };
    let home = resolve_home(environ, fallback_home);
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(xdg) = resolve_xdg(environ, fallback_home, name, fallback) {
        bases.push(xdg);
    }
    if let Some(mut h) = home {
        for part in fallback {
            h.push(part);
        }
        bases.push(h);
    }
    let mut roots: Vec<PathBuf> = bases
        .into_iter()
        .map(|b| b.join("tofu").join(leaf))
        .collect();
    if is_temporary_disk_purpose(purpose) {
        roots.insert(0, temporary_candidate(purpose, temporary_root, uid)?);
    }
    let mut deduped: Vec<String> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for r in roots {
        if seen.insert(r.clone()) {
            deduped.push(r.to_string_lossy().into_owned());
        }
    }
    Ok(deduped)
}

pub fn reserve_bytes(total_bytes: i64) -> i64 {
    let total = total_bytes.max(0);
    let frac = ((total as f64) * 0.05) as i64;
    let floored = RESERVE_FLOOR_BYTES.max(frac);
    (total / 4).min(RESERVE_CEILING_BYTES).min(floored)
}

pub fn has_free_inodes_math(total: i64, avail: i64, required: i64) -> bool {
    if total <= 0 {
        return true;
    }
    let reserve = (total / 4).min(128i64.max(8192i64.min(total / 100)));
    avail > 0 && avail - required.max(0) >= reserve
}

pub fn has_free_space_math(free: i64, total: i64, required_bytes: i64, inodes_ok: bool) -> bool {
    free > 0 && free - required_bytes.max(0) >= reserve_bytes(total) && inodes_ok
}

fn read_tmpfiles_text() -> String {
    let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in TMPFILES_DIRECTORIES {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".conf") {
                chosen.entry(name).or_insert_with(|| entry.path());
            }
        }
    }
    let mut parts: Vec<String> = Vec::new();
    for path in chosen.values() {
        if let Ok(bytes) = fs::read(path) {
            parts.push(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    parts.join("\n")
}

fn tmpfiles_ages(path: &str, text: &str) -> bool {
    let mut ancestors: Vec<String> = Vec::new();
    let mut cur = Path::new(path);
    ancestors.push(cur.to_string_lossy().into_owned());
    while let Some(parent) = cur.parent() {
        ancestors.push(parent.to_string_lossy().into_owned());
        if parent == cur {
            break;
        }
        cur = parent;
    }
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.is_empty() || fields[0].starts_with('#') || fields.len() < 6 {
            continue;
        }
        let first_ch = fields[0].chars().next().unwrap_or(' ');
        if !matches!(first_ch, 'd' | 'D' | 'e' | 'v' | 'q' | 'Q' | 'C') || fields[5] == "-" {
            continue;
        }
        let mut pattern = fields[1].replace("%%", "\0");
        while let Some(idx) = pattern.find('%') {
            let mut end = idx + 1;
            if end < pattern.len() {
                if let Some(ch) = pattern[end..].chars().next() {
                    end += ch.len_utf8();
                }
            }
            pattern.replace_range(idx..end, "*");
        }
        let unescaped = pattern.replace('\0', "%");
        let trimmed = unescaped.trim_end_matches('/');
        let norm_pat = if trimmed.is_empty() { "/" } else { trimmed };
        if ancestors.iter().any(|anc| fnmatch_case(anc, norm_pat)) {
            return true;
        }
    }
    false
}

fn conventionally_age_cleaned(resolved: &str) -> bool {
    AGE_CLEANED_ROOTS.iter().any(|root| {
        let r = resolve_non_strict(Path::new(root))
            .to_string_lossy()
            .into_owned();
        is_within(resolved, &r)
    })
}

fn has_cron_cleaner_on_path() -> bool {
    let path_var = std::env::var("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        for cleaner in CRON_AGE_CLEANERS {
            let cand = dir.join(cleaner);
            if crate::serverctl::common::is_executable_file(&cand) {
                return true;
            }
        }
    }
    false
}

fn age_cleaned(
    path: &str,
    temporary_root: &str,
    tmpfiles_text: Option<&str>,
    cron_cleaners: Option<&[String]>,
    platform: &str,
) -> bool {
    let resolved = resolve_non_strict(&expanduser(path, None))
        .to_string_lossy()
        .into_owned();
    if conventionally_age_cleaned(&resolved) {
        return true;
    }
    let owned_tf;
    let tf = match tmpfiles_text {
        Some(t) => t,
        None => {
            owned_tf = read_tmpfiles_text();
            &owned_tf
        }
    };
    if !tf.is_empty() && tmpfiles_ages(&resolved, tf) {
        return true;
    }
    if !is_within(&resolved, temporary_root) {
        return false;
    }
    if !platform.starts_with("linux") {
        return true;
    }
    match cron_cleaners {
        Some(list) => !list.is_empty(),
        None => has_cron_cleaner_on_path(),
    }
}

fn dedicated_temporary_disk(target: &Volume, temporary_root: &str) -> bool {
    if target.storage_class != "local-block" {
        return false;
    }
    let mp = if target.mount_point.is_empty() {
        "/"
    } else {
        &target.mount_point
    };
    resolve_non_strict(Path::new(mp)).to_string_lossy() == temporary_root
}

fn persistence_admitted(purpose: &str, mode: &str, persistence: &str) -> bool {
    if persistence == "ephemeral" {
        return false;
    }
    if persistence == "unknown" && is_unreconstructible_purpose(purpose) {
        return mode == "on";
    }
    true
}

fn same_volume(source: &Volume, target: &Volume, source_path: &str, target_path: &str) -> bool {
    if !source.device.is_empty() && !target.device.is_empty() {
        return source.device == target.device;
    }
    #[cfg(unix)]
    {
        if let (Ok(s), Ok(t)) = (fs::metadata(source_path), fs::metadata(target_path)) {
            return s.dev() == t.dev();
        }
    }
    let _ = (source_path, target_path);
    false
}

#[allow(clippy::too_many_arguments)]
fn placement_json(
    selected: bool,
    purpose: &str,
    mode: &str,
    reason: &str,
    root: &str,
    source: &Volume,
    target: &Volume,
    source_latency_us: Option<f64>,
    target_latency_us: Option<f64>,
    free_bytes: Option<i64>,
) -> Value {
    json!({
        "selected": selected,
        "purpose": purpose,
        "mode": mode,
        "reason": reason,
        "root": root,
        "source": source.to_json(),
        "target": target.to_json(),
        "source_latency_us": source_latency_us,
        "target_latency_us": target_latency_us,
        "free_bytes": free_bytes,
    })
}

fn round_1(val: f64) -> f64 {
    (val * 10.0).round() / 10.0
}

fn as_status(payload: &Value) -> OpsResult<Value> {
    let source = payload
        .get("source")
        .map(Volume::from_json)
        .unwrap_or_default();
    let target = payload
        .get("target")
        .map(Volume::from_json)
        .unwrap_or_default();
    let src_lat = payload.get("source_latency_us").and_then(Value::as_f64);
    let tgt_lat = payload.get("target_latency_us").and_then(Value::as_f64);
    let speedup = match (src_lat, tgt_lat) {
        (Some(s), Some(t)) if s != 0.0 && t != 0.0 => Some(round_1(s / t)),
        _ => None,
    };
    Ok(json!({
        "selected": bool_field(payload, "selected", false),
        "purpose": opt_str_field(payload, "purpose").unwrap_or(""),
        "mode": opt_str_field(payload, "mode").unwrap_or(""),
        "reason": opt_str_field(payload, "reason").unwrap_or(""),
        "root": opt_str_field(payload, "root").unwrap_or(""),
        "sourceFilesystem": source.filesystem_type,
        "sourceClass": source.storage_class,
        "targetFilesystem": target.filesystem_type,
        "targetClass": target.storage_class,
        "targetPersistence": target.persistence,
        "sourceLatencyUs": src_lat.map(round_1),
        "targetLatencyUs": tgt_lat.map(round_1),
        "speedup": speedup,
        "freeBytes": payload.get("free_bytes").and_then(Value::as_i64),
    }))
}

fn choose_phase1(payload: &Value) -> OpsResult<Value> {
    let source_path = str_field(payload, "source_path")?;
    let purpose = str_field(payload, "purpose")?;
    let mode = str_field(payload, "mode")?;
    let is_posix = bool_field(payload, "is_posix", true);
    let required_bytes = i64_field(payload, "required_bytes", 0);
    let mountinfo_text = opt_str_field(payload, "mountinfo_text");
    let ephemeral_roots = str_vec_field(payload, "ephemeral_roots");
    let temporary_root = str_field(payload, "temporary_root")?;
    let temp_candidate = opt_str_field(payload, "temp_candidate").unwrap_or("");
    let scratch = opt_str_field(payload, "scratch");
    let temp_age_cleaned = bool_field(payload, "temp_age_cleaned", false);

    if mode == "off" {
        return Ok(json!({
            "done": true,
            "placement": placement_json(false, purpose, mode, "disabled", "", &Volume::default(), &Volume::default(), None, None, None),
        }));
    }
    if !is_posix {
        return Ok(json!({
            "done": true,
            "placement": placement_json(false, purpose, mode, "unsupported-platform", "", &Volume::default(), &Volume::default(), None, None, None),
        }));
    }
    let source = describe_volume(source_path, mountinfo_text, &ephemeral_roots);
    if mode == "auto"
        && (is_local_class(&source.storage_class) || source.storage_class == "memory-filesystem")
    {
        return Ok(json!({
            "done": true,
            "placement": placement_json(false, purpose, mode, "source-local", "", &source, &Volume::default(), None, None, None),
        }));
    }
    let source_resolved = resolve_non_strict(&expanduser(source_path, None));
    let source_directory = nearest_existing(&source_resolved)
        .to_string_lossy()
        .into_owned();

    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut reason = "no-candidate".to_owned();
    let mut last_target = Volume::default();
    let mut passed: Vec<Value> = Vec::new();

    for entry in &candidates {
        let cand_str = opt_str_field(entry, "candidate").unwrap_or("");
        let is_abs = Path::new(cand_str).is_absolute();
        if !is_abs {
            reason = "candidate-not-absolute".to_owned();
            continue;
        }
        let existing = opt_str_field(entry, "existing").unwrap_or("");
        let accessible = bool_field(entry, "accessible", false);
        if !accessible {
            reason = "candidate-unusable".to_owned();
            continue;
        }
        let target = describe_volume(existing, mountinfo_text, &ephemeral_roots);
        last_target = target.clone();
        if is_remote_class(&target.storage_class) || target.storage_class == "memory-filesystem" {
            reason = "candidate-not-local".to_owned();
            continue;
        }
        if purpose == PURPOSE_INDEXES && !is_local_class(&target.storage_class) {
            reason = "candidate-not-local".to_owned();
            continue;
        }
        if !target.executable && purpose != PURPOSE_INDEXES {
            reason = "candidate-noexec".to_owned();
            continue;
        }
        let mut persistence = target.persistence.clone();
        let cand_resolved = resolve_non_strict(Path::new(cand_str))
            .to_string_lossy()
            .into_owned();
        if !temp_candidate.is_empty() && cand_str == temp_candidate {
            if scratch.is_none()
                || !dedicated_temporary_disk(&target, temporary_root)
                || temp_age_cleaned
            {
                reason = "candidate-persistence-ephemeral".to_owned();
                continue;
            }
            persistence = "unknown".to_owned();
        } else if conventionally_age_cleaned(&cand_resolved) {
            reason = "candidate-persistence-ephemeral".to_owned();
            continue;
        } else if scratch.is_some() && target.storage_class == "container-overlay" {
            reason = "candidate-overlay-beside-temporary-disk".to_owned();
            continue;
        }
        if !persistence_admitted(purpose, mode, &persistence) {
            reason = format!("candidate-persistence-{persistence}");
            continue;
        }
        if same_volume(&source, &target, &source_directory, existing) {
            reason = "candidate-on-source-volume".to_owned();
            continue;
        }
        let usage_free = entry.get("free").and_then(Value::as_i64);
        let usage_total = entry.get("total").and_then(Value::as_i64);
        let (Some(free), Some(total)) = (usage_free, usage_total) else {
            reason = "candidate-unusable".to_owned();
            continue;
        };
        if free <= 0 || free - required_bytes.max(0) < reserve_bytes(total) {
            reason = "insufficient-space".to_owned();
            continue;
        }
        if !bool_field(entry, "has_inodes", true) {
            reason = "insufficient-inodes".to_owned();
            continue;
        }
        passed.push(json!({
            "candidate": cand_str,
            "existing": existing,
            "free": free,
            "target": target.to_json(),
        }));
    }

    Ok(json!({
        "done": false,
        "source": source.to_json(),
        "source_directory": source_directory,
        "last_target": last_target.to_json(),
        "reason": reason,
        "passed": passed,
    }))
}

fn choose_phase2(payload: &Value) -> OpsResult<Value> {
    let purpose = str_field(payload, "purpose")?;
    let mode = str_field(payload, "mode")?;
    let source = payload
        .get("source")
        .map(Volume::from_json)
        .unwrap_or_default();
    let source_directory = opt_str_field(payload, "source_directory").unwrap_or("");
    let last_target = payload
        .get("last_target")
        .map(Volume::from_json)
        .unwrap_or_default();
    let mut reason = opt_str_field(payload, "reason")
        .unwrap_or("no-candidate")
        .to_owned();
    let create = bool_field(payload, "create", true);
    let use_native_latency = bool_field(payload, "use_native_latency", false);
    let uid = payload_uid(payload);
    let passed = payload
        .get("passed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut source_latency: Option<f64> = payload.get("source_latency").and_then(Value::as_f64);
    let mut eligible: Vec<(i64, String, Volume, Option<f64>)> = Vec::new();
    let mut final_last_target = last_target;

    for item in &passed {
        let cand_str = opt_str_field(item, "candidate").unwrap_or("").to_owned();
        let existing = opt_str_field(item, "existing").unwrap_or("");
        let free = i64_field(item, "free", 0);
        let target = item
            .get("target")
            .map(Volume::from_json)
            .unwrap_or_default();
        final_last_target = target.clone();
        let mut target_latency: Option<f64> = None;
        if mode == "auto" {
            if source_latency.is_none() && use_native_latency {
                source_latency = measure_lookup_latency(source_directory, LATENCY_SAMPLES);
            }
            target_latency = if use_native_latency {
                measure_lookup_latency(existing, LATENCY_SAMPLES)
            } else {
                item.get("target_latency").and_then(Value::as_f64)
            };
            let (Some(src_l), Some(tgt_l)) = (source_latency, target_latency) else {
                reason = "latency-unmeasured".to_owned();
                continue;
            };
            if src_l == 0.0 || tgt_l == 0.0 {
                reason = "latency-unmeasured".to_owned();
                continue;
            }
            if !is_remote_class(&source.storage_class) && src_l < SLOW_LOOKUP_US {
                return Ok(placement_json(
                    false,
                    purpose,
                    mode,
                    "source-fast",
                    "",
                    &source,
                    &target,
                    Some(src_l),
                    Some(tgt_l),
                    Some(free),
                ));
            }
            if src_l / tgt_l < MIN_SPEEDUP {
                reason = "insufficient-speedup".to_owned();
                continue;
            }
        }
        eligible.push((free, cand_str, target, target_latency));
    }

    // Stable sort descending by free space (candidate order breaks ties).
    eligible.sort_by_key(|a| std::cmp::Reverse(a.0));

    for (free, cand_str, target, target_latency) in eligible {
        let cand_path = Path::new(&cand_str);
        let ok = if create {
            ensure_private_dir_strict(cand_path, uid).is_ok()
        } else if fs::symlink_metadata(cand_path).is_ok() {
            is_private_dir(cand_path, uid)
        } else {
            true
        };
        if !ok {
            reason = "candidate-unusable".to_owned();
            continue;
        }
        return Ok(placement_json(
            true,
            purpose,
            mode,
            "selected",
            &cand_str,
            &source,
            &target,
            source_latency,
            target_latency,
            Some(free),
        ));
    }

    Ok(placement_json(
        false,
        purpose,
        mode,
        &reason,
        "",
        &source,
        &final_last_target,
        source_latency,
        None,
        None,
    ))
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_lp_source_timestamp_is_stable" => {
            let mtime_ns = payload
                .get("mtime_ns")
                .and_then(Value::as_i64)
                .map(i128::from)
                .ok_or_else(|| OpsError::value_error("missing mtime_ns"))?;
            let ctime_ns = payload
                .get("ctime_ns")
                .and_then(Value::as_i64)
                .map(i128::from)
                .ok_or_else(|| OpsError::value_error("missing ctime_ns"))?;
            let now_ns = payload
                .get("now_ns")
                .and_then(Value::as_i64)
                .map(i128::from)
                .unwrap_or_else(unix_now_ns);
            Ok(Value::Bool(
                now_ns - mtime_ns.max(ctime_ns) >= 2_000_000_000,
            ))
        }
        "serverctl_lp_classify_filesystem" => {
            let fs_type = str_field(payload, "filesystem_type")?;
            Ok(Value::String(classify_filesystem(fs_type).to_owned()))
        }
        "serverctl_lp_read_mountinfo" => Ok(Value::String(read_mountinfo())),
        "serverctl_lp_describe_volume" => {
            let path = str_field(payload, "path")?;
            let mountinfo = opt_str_field(payload, "mountinfo_text");
            let ephemeral = str_vec_field(payload, "ephemeral_roots");
            Ok(describe_volume(path, mountinfo, &ephemeral).to_json())
        }
        "serverctl_lp_measure_lookup_latency" => {
            let dir = str_field(payload, "directory")?;
            let samples = i64_field(payload, "samples", LATENCY_SAMPLES as i64).max(3) as usize;
            Ok(match measure_lookup_latency(dir, samples) {
                Some(v) => json!(v),
                None => Value::Null,
            })
        }
        "serverctl_lp_placement_mode" => {
            let purpose = str_field(payload, "purpose")?;
            let env_val = opt_str_field(payload, "env_value");
            Ok(Value::String(placement_mode(purpose, env_val)?.to_owned()))
        }
        "serverctl_lp_candidate_roots" => {
            let purpose = str_field(payload, "purpose")?;
            let environ = str_map_field(payload, "environ");
            let temp_root = str_field(payload, "temporary_root")?;
            let uid = payload_uid(payload);
            let home = opt_str_field(payload, "home");
            let roots = candidate_roots(purpose, &environ, temp_root, uid, home)?;
            Ok(json!(roots))
        }
        "serverctl_lp_workspace_namespace" => {
            let data_root = str_field(payload, "data_root")?;
            let resolved = resolve_non_strict(Path::new(data_root))
                .to_string_lossy()
                .into_owned();
            let digest = sha256_bytes(resolved.as_bytes());
            Ok(Value::String(digest[..12].to_owned()))
        }
        "serverctl_lp_ensure_private_directory" => {
            let path = str_field(payload, "path")?;
            let uid = payload_uid(payload);
            ensure_private_dir_strict(Path::new(path), uid)?;
            Ok(Value::Null)
        }
        "serverctl_lp_reserve_bytes" => {
            let total = i64_field(payload, "total_bytes", 0);
            Ok(json!(reserve_bytes(total)))
        }
        "serverctl_lp_has_free_inodes" => {
            let total = i64_field(payload, "total_inodes", 0);
            let avail = i64_field(payload, "avail_inodes", 0);
            let req = i64_field(payload, "required", 0);
            Ok(Value::Bool(has_free_inodes_math(total, avail, req)))
        }
        "serverctl_lp_has_free_space" => {
            let free = i64_field(payload, "free_bytes", 0);
            let total = i64_field(payload, "total_bytes", 0);
            let req = i64_field(payload, "required_bytes", 0);
            let inodes_ok = bool_field(payload, "inodes_ok", true);
            Ok(Value::Bool(has_free_space_math(
                free, total, req, inodes_ok,
            )))
        }
        "serverctl_lp_age_cleaned" => {
            let path = str_field(payload, "path")?;
            let temp_root = str_field(payload, "temporary_root")?;
            let tmpfiles = opt_str_field(payload, "tmpfiles_text");
            let cron_cleaners = payload
                .get("cron_cleaners")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>()
                });
            let platform = opt_str_field(payload, "platform").unwrap_or("linux");
            Ok(Value::Bool(age_cleaned(
                path,
                temp_root,
                tmpfiles,
                cron_cleaners.as_deref(),
                platform,
            )))
        }
        "serverctl_lp_scratch_disk" => {
            let temp_root = str_field(payload, "temporary_root")?;
            let mountinfo = opt_str_field(payload, "mountinfo_text");
            let is_cleaned = bool_field(payload, "age_cleaned", false);
            let vol = describe_volume(temp_root, mountinfo, &[]);
            if dedicated_temporary_disk(&vol, temp_root) && !is_cleaned {
                Ok(Value::String(temp_root.to_owned()))
            } else {
                Ok(Value::Null)
            }
        }
        "serverctl_lp_choose_phase1" => choose_phase1(payload),
        "serverctl_lp_choose_phase2" => choose_phase2(payload),
        "serverctl_lp_as_status" => as_status(payload),
        _ => Err(OpsError::value_error(format!(
            "unknown local_placement op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filesystem_classification_matches_contract() {
        assert_eq!(classify_filesystem("ext4"), "local-block");
        assert_eq!(classify_filesystem("xfs"), "local-block");
        assert_eq!(classify_filesystem("fuse.bgfuse"), "network-filesystem");
        assert_eq!(classify_filesystem("fuse.rclone"), "userspace-filesystem");
        assert_eq!(classify_filesystem("tmpfs"), "memory-filesystem");
        assert_eq!(classify_filesystem("overlay"), "container-overlay");
        assert_eq!(classify_filesystem("squashfs"), "unknown");
    }

    #[test]
    fn tmpfiles_aging_rules_match_systemd_tmpfiles() {
        let host = "D /tmp 1777 root root -\nD! /tmp/.X11-unix 1777 root root 10d\nx /tmp/systemd-private-%b-*\n";
        assert!(!tmpfiles_ages("/tmp/tofu-1000-lanes", host));
        assert!(tmpfiles_ages(
            "/tmp/tofu-1000-lanes",
            "q /tmp 1777 root root 10d\n"
        ));
        assert!(tmpfiles_ages(
            "/tmp/tofu-1000-lanes",
            "d /tmp/tofu-* 0700 - - 2d\n"
        ));
        assert!(!tmpfiles_ages(
            "/tmp/tofu-1000-lanes",
            "v /tmp/other 1777 root root 10d\n"
        ));
    }

    #[test]
    fn reserves_match_bounds() {
        assert_eq!(reserve_bytes(GIB), GIB / 4);
        assert_eq!(reserve_bytes(100_000 * GIB), 8 * GIB);
        assert!(has_free_inodes_math(1000, 620, 492));
        assert!(!has_free_inodes_math(1000, 620, 493));
        assert!(has_free_inodes_math(0, 0, 0));
    }
}
