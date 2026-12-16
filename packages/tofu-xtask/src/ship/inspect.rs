use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::planner::LiveSnapshot;
use super::probe::{http_get_json, tail_lines};

pub(super) const DEFAULT_SERVER_PORT: u16 = 15000;
pub(super) const DEFAULT_SUPERVISOR_PORT: u16 = 15001;
/// Matches `packages/tofu-server/tests/server_binary.rs` startup bound.
pub(super) const EPHEMERAL_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Matches `scripts/deploy_local.sh` post-restart digest poll bound.
pub(super) const LIVE_DIGEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Loopback HTTP probe I/O timeout (matches `scripts/smoke_server.sh`'s `curl -m 10`).
pub(super) const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);

// ── Git, digest & script helpers ────────────────────────────────────────────

pub(super) fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

pub(super) fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub(super) fn short_hash(value: &str) -> &str {
    &value[..value.len().min(12)]
}

pub(super) fn git_head(root: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("git rev-parse HEAD: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(super) fn git_changed_files_since(root: &Path, base_rev: Option<&str>) -> Vec<String> {
    let mut files = BTreeSet::new();
    let root_s = root.to_string_lossy().to_string();
    if let Some(base) = base_rev.filter(|s| !s.is_empty()) {
        if let Ok(out) = Command::new("git")
            .args([
                "-C",
                &root_s,
                "diff",
                "--name-only",
                &format!("{base}..HEAD"),
            ])
            .output()
        {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let t = line.trim();
                    if !t.is_empty() {
                        files.insert(t.to_owned());
                    }
                }
            }
        }
    }
    // Always include tracked uncommitted changes (excluding generated static/vite).
    if let Ok(out) = Command::new("git")
        .args([
            "-C",
            &root_s,
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--",
            ".",
            ":(exclude)static/vite",
            ":(exclude)static/.vite-build-*",
        ])
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.len() > 3 {
                    let path_part = line[3..].trim();
                    let final_path = path_part
                        .rsplit_once(" -> ")
                        .map(|(_, dst)| dst)
                        .unwrap_or(path_part);
                    if !final_path.is_empty() {
                        files.insert(final_path.to_owned());
                    }
                }
            }
        }
    }
    files.into_iter().collect()
}

pub(super) fn measure_frontend_bundle(root: &Path) -> Result<Value, String> {
    let tool = root.join("scripts/frontend_bundle_digest.mjs");
    let out = Command::new("node")
        .arg(&tool)
        .arg("--project")
        .arg(root)
        .arg("--path")
        .arg("static/vite")
        .output()
        .map_err(|e| format!("run frontend_bundle_digest.mjs: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "frontend bundle missing or malformed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| "frontend_bundle_digest.mjs produced empty output".to_owned())?;
    serde_json::from_str(last_line)
        .map_err(|e| format!("parse frontend_bundle_digest.mjs JSON: {e}"))
}

pub(super) fn build_frontend_bundle(
    root: &Path,
    scratch: &Path,
    quiet: bool,
) -> Result<u64, String> {
    let started = Instant::now();
    if !quiet {
        eprintln!("[ship] building frontend bundle (npm run build:frontend)...");
    }
    let out = Command::new("npm")
        .args(["run", "build:frontend"])
        .current_dir(root)
        .env("TMPDIR", scratch)
        .env("TOFU_FRONTEND_BUDGET_POLICY", "report")
        .output()
        .map_err(|e| format!("spawn npm run build:frontend: {e}"))?;
    if !out.status.success() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Err(format!(
            "npm run build:frontend failed (exit {:?}):\n{}",
            out.status.code(),
            tail_lines(&combined, 25)
        ));
    }
    Ok(started.elapsed().as_millis() as u64)
}

pub(super) fn run_smoke_gate(
    root: &Path,
    base_url: &str,
    expected_manifest_sha: Option<&str>,
    scratch: &Path,
) -> (bool, i32, u64, String) {
    let started = Instant::now();
    let mut cmd = Command::new("bash");
    cmd.arg(root.join("scripts/smoke_server.sh"))
        .arg(base_url)
        .current_dir(root)
        .env("TMPDIR", scratch);
    if let Some(sha) = expected_manifest_sha {
        cmd.env("TOFU_SMOKE_FRONTEND_MANIFEST_SHA256", sha);
    }
    match cmd.output() {
        Ok(out) => {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (
                out.status.success(),
                out.status.code().unwrap_or(-1),
                started.elapsed().as_millis() as u64,
                tail_lines(&combined, 15),
            )
        }
        Err(e) => (
            false,
            -1,
            started.elapsed().as_millis() as u64,
            format!("spawn smoke_server.sh failed: {e}"),
        ),
    }
}

pub(super) fn inspect_live(root: &Path, server_url: &str, supervisor_url: &str) -> LiveSnapshot {
    let mut snap = LiveSnapshot::default();

    if let Ok((200, health)) = http_get_json(server_url, "/api/health") {
        snap.server_up = health.get("ok").and_then(Value::as_bool) == Some(true);
        snap.running_binary_sha = health
            .pointer("/codeFingerprint/digest")
            .and_then(Value::as_str)
            .map(str::to_owned);
        snap.live_frontend_ok = health
            .pointer("/frontend/ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.live_frontend_degraded = health
            .pointer("/frontend/degraded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }

    if let Ok((200, mgr_health)) = http_get_json(supervisor_url, "/health") {
        snap.manager_up = mgr_health.get("ok").and_then(Value::as_bool) == Some(true);
        snap.manager_running_sha = mgr_health
            .pointer("/executable/sha256")
            .or_else(|| mgr_health.get("binarySha256"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    let encoded_root: String = root
        .to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    if let Ok((200, sup_status)) = http_get_json(
        supervisor_url,
        &format!("/status?projectPath={encoded_root}"),
    ) {
        snap.running_revision = sup_status
            .pointer("/workerRuntime/sourceRevision")
            .or_else(|| sup_status.pointer("/lastRestart/serverSourceRevision"))
            .and_then(Value::as_str)
            .filter(|s| s.len() == 40)
            .map(str::to_owned);
    }

    let current_slot = root.join("data/releases/current");
    if let Ok(resolved) = fs::canonicalize(&current_slot) {
        snap.has_slot_server = resolved.join("tofu-server").is_file();
        snap.has_slot_engine = resolved.join("tofu-engine").is_file();
        snap.has_slot_sql_authority = resolved.join("tofu-sql-authority").is_file();
        if let Ok(manifest_text) = fs::read_to_string(resolved.join("manifest.json")) {
            if let Ok(manifest) = serde_json::from_str::<Value>(&manifest_text) {
                snap.release_slot_sha = manifest
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if snap.running_revision.is_none() {
                    snap.running_revision = manifest
                        .get("sourceRevision")
                        .and_then(Value::as_str)
                        .filter(|s| s.len() == 40)
                        .map(str::to_owned);
                }
            }
        }
        if let Ok(receipt_text) = fs::read_to_string(resolved.join("deploy-receipt.json")) {
            if let Ok(receipt) = serde_json::from_str::<Value>(&receipt_text) {
                snap.release_slot_verified =
                    receipt.get("state").and_then(Value::as_str) == Some("verified");
            }
        }
    }

    let mgr_current = root.join("data/releases/manager-current/tofu-manager");
    if mgr_current.is_file() {
        snap.has_slot_manager = true;
        snap.manager_published_sha = sha256_file(&mgr_current).ok();
    }

    let tofu_db_bin = {
        let target_p = target_dir(root).join("release/tofu-db");
        if target_p.is_file() {
            Some(target_p)
        } else {
            let slot_p = root.join("data/releases/current/tofu-db");
            slot_p.is_file().then_some(slot_p)
        }
    };
    if let Some(path) = tofu_db_bin {
        snap.has_tofu_db = true;
        snap.tofu_db_sha = sha256_file(&path).ok();
    }

    snap.frontend_bundle_present = root.join("static/vite/manifest.json").is_file();
    snap
}

pub(super) fn target_dir(root: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("CARGO_TARGET_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            return if candidate.is_absolute() {
                candidate
            } else {
                root.join(candidate)
            };
        }
    }
    root.join("target")
}

pub(super) struct TempDirDrop(pub(super) PathBuf);

impl Drop for TempDirDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
