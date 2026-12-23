//! Native `tofu update` CLI: Ed25519-verified remote release check, resumable
//! multi-mirror download, delta frontend hot-swap, background staging, atomic
//! slot activation, health-gated automatic rollback, and operator signing tools.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tofu_core_utils::network_auth::sync_http::SyncHttpClient;
use tofu_core_utils::self_update::{
    DownloadChoice, HostPlatform, ReleaseChannel, ReleaseError, ReleaseManifest,
    ReleaseSigningKeypair, ReleaseSlotStore, TrustedReleaseKeys, UpdatePlan,
};
use tofu_manager::json::python_pretty;

use crate::{ctl, healthcheck};

const DEFAULT_RELEASES_BASE: &str = "https://github.com/rangehow/ToFu/releases";
const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
const MAX_SIGNATURE_BYTES: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const HEALTH_ROLLBACK_WAIT_SECS: &str = "30";

#[derive(Clone, Debug, Default)]
struct UpdateOptions {
    project: Option<PathBuf>,
    channel: Option<ReleaseChannel>,
    version: Option<String>,
    manifest_url: Option<String>,
    mirrors: Vec<String>,
    pubkey: Option<PathBuf>,
    allow_unsigned: bool,
    force: bool,
    no_restart: bool,
    no_probe: bool,
    json: bool,
}

fn print_usage() {
    println!(
        "\
Usage: tofu update [ACTION] [OPTIONS]

Signed remote release updater and slot manager.

Actions:
  apply (default)   Check, download, verify, stage, switch, and verify health (auto-rollback on failure)
  check             Check remote signed manifest and report optimal update strategy
  stage             Download, verify, and pre-stage the release slot without activating or restarting
  rollback          Atomically roll back `current` to the previous known-good release slot
  status            Show active slot, previous slot, staged slot, installed versions, and rollback state
  keygen            Generate an Ed25519 release signing keypair (--secret PATH --public PATH)
  sign              Sign a release manifest with a secret key (--manifest PATH --secret PATH [--out PATH])
  verify            Verify a release manifest against its detached signature (--manifest PATH --signature PATH)

Common options:
  --project PATH        Install root (default: auto-detected)
  --channel NAME        Release channel: stable | beta | nightly (default: saved or TOFU_UPDATE_CHANNEL)
  --version TAG         Pin a specific release tag (e.g. v0.20.0)
  --manifest-url URL    Explicit release-manifest.json URL (https://, http://, or file://)
  --mirror URL          Prepend a preferred artifact mirror base URL (repeatable)
  --pubkey PATH         Pin an explicit Ed25519 public key registry JSON file
  --allow-unsigned      Allow unsigned manifest (local testing only)
  --force               Ignore staged rollout percentage and reinstall same version if pinned
  --no-restart          Do not restart a running managed server after slot switch
  --json                Emit machine-readable JSON
  -h, --help            Show this help"
    );
}

pub fn run_cli(args: &[String]) -> i32 {
    let (action, rest) = match args.first().map(String::as_str) {
        None => ("apply", args),
        Some("-h" | "--help" | "help") => {
            print_usage();
            return 0;
        }
        Some(
            act @ ("apply" | "check" | "stage" | "rollback" | "status" | "keygen" | "sign"
            | "verify"),
        ) => (act, &args[1..]),
        Some(flag) if flag.starts_with('-') => ("apply", args),
        Some(other) => {
            eprintln!("error: unknown `tofu update` action `{other}`");
            print_usage();
            return 2;
        }
    };

    match action {
        "keygen" => cmd_keygen(rest),
        "sign" => cmd_sign(rest),
        "verify" => cmd_verify(rest),
        _ => {
            let opts = match parse_update_options(rest) {
                Ok(Some(opts)) => opts,
                Ok(None) => {
                    print_usage();
                    return 0;
                }
                Err(msg) => {
                    eprintln!("tofu update: {msg}");
                    return 2;
                }
            };
            let res = match action {
                "status" => cmd_status(&opts),
                "check" => cmd_check(&opts),
                "stage" => cmd_apply(&opts, true),
                "apply" => cmd_apply(&opts, false),
                "rollback" => cmd_rollback(&opts),
                other => Err(format!("unsupported `tofu update` action `{other}`")),
            };
            match res {
                Ok(payload) => {
                    if opts.json {
                        println!("{}", python_pretty(&payload));
                    } else if let Some(summary) = payload.get("summary").and_then(Value::as_str) {
                        println!("{summary}");
                    }
                    0
                }
                Err(msg) => {
                    if opts.json {
                        println!(
                            "{}",
                            python_pretty(&json!({"ok": false, "action": action, "error": msg}))
                        );
                    } else {
                        eprintln!("tofu update {action}: {msg}");
                    }
                    1
                }
            }
        }
    }
}

fn parse_update_options(args: &[String]) -> Result<Option<UpdateOptions>, String> {
    let mut opts = UpdateOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = |i: usize, flag: &str| -> Result<String, String> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg {
            "-h" | "--help" => return Ok(None),
            "--project" => {
                opts.project = Some(PathBuf::from(next(i, "--project")?));
                i += 2;
            }
            s if s.starts_with("--project=") => {
                opts.project = Some(PathBuf::from(&s["--project=".len()..]));
                i += 1;
            }
            "--channel" => {
                let raw = next(i, "--channel")?;
                opts.channel = Some(ReleaseChannel::parse(&raw).ok_or_else(|| {
                    format!("invalid --channel `{raw}` (use stable|beta|nightly)")
                })?);
                i += 2;
            }
            "--version" => {
                opts.version = Some(next(i, "--version")?);
                i += 2;
            }
            "--manifest-url" => {
                opts.manifest_url = Some(next(i, "--manifest-url")?);
                i += 2;
            }
            "--mirror" => {
                opts.mirrors.push(next(i, "--mirror")?);
                i += 2;
            }
            "--pubkey" => {
                opts.pubkey = Some(PathBuf::from(next(i, "--pubkey")?));
                i += 2;
            }
            "--allow-unsigned" => {
                opts.allow_unsigned = true;
                i += 1;
            }
            "--force" => {
                opts.force = true;
                i += 1;
            }
            "--no-restart" => {
                opts.no_restart = true;
                i += 1;
            }
            "--no-probe" => {
                opts.no_probe = true;
                i += 1;
            }
            "--json" => {
                opts.json = true;
                i += 1;
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    Ok(Some(opts))
}

fn resolve_install_root(opts: &UpdateOptions) -> PathBuf {
    crate::resolve_project_root(opts.project.as_deref())
}

fn resolve_channel(opts: &UpdateOptions, saved: ReleaseChannel) -> ReleaseChannel {
    if let Some(ch) = opts.channel {
        return ch;
    }
    if let Ok(raw) = std::env::var("TOFU_UPDATE_CHANNEL") {
        if let Some(ch) = ReleaseChannel::parse(&raw) {
            return ch;
        }
    }
    saved
}

fn candidate_manifest_urls(opts: &UpdateOptions, channel: ReleaseChannel) -> Vec<String> {
    let mut urls = Vec::new();
    let filename = channel.manifest_filename();
    if let Some(explicit) = opts
        .manifest_url
        .clone()
        .or_else(|| std::env::var("TOFU_RELEASE_MANIFEST_URL").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        urls.push(explicit);
    }
    for mirror in &opts.mirrors {
        let base = mirror.trim().trim_end_matches('/');
        if !base.is_empty() {
            urls.push(format!("{base}/{filename}"));
        }
    }
    let releases_base = std::env::var("TOFU_RELEASES_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_BASE.to_owned());
    if let Some(ver) = opts
        .version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let tag = if ver.starts_with('v') {
            ver.to_owned()
        } else {
            format!("v{ver}")
        };
        urls.push(format!("{releases_base}/download/{tag}/{filename}"));
    } else {
        urls.push(format!("{releases_base}/latest/download/{filename}"));
    }
    urls
}

fn build_http_agent() -> SyncHttpClient {
    SyncHttpClient::new()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .user_agent(format!("tofu-updater/{}", crate::BUILTIN_APP_VERSION))
}

fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let stripped = url.strip_prefix("file://")?;
    Some(PathBuf::from(stripped))
}

fn fetch_bytes_once(
    agent: &SyncHttpClient,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(path) = file_url_to_path(url) {
        return crate::companion::read_bounded_file_nofollow(&path, max_bytes);
    }
    let response = agent
        .get(url)
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?;
    response
        .into_bytes_bounded(max_bytes)
        .map_err(|e| format!("read {url}: {e}"))
}

struct VerifiedManifest {
    manifest: ReleaseManifest,
    source_url: String,
    verified_key_id: Option<String>,
}

fn fetch_and_verify_manifest(
    opts: &UpdateOptions,
    channel: ReleaseChannel,
) -> Result<VerifiedManifest, String> {
    let agent = build_http_agent();
    let urls = candidate_manifest_urls(opts, channel);
    let env_keys = std::env::var("TOFU_RELEASE_PUBLIC_KEYS").ok();
    let trusted =
        TrustedReleaseKeys::load_with_overrides(opts.pubkey.as_deref(), env_keys.as_deref())
            .map_err(|e| e.to_string())?;

    let mut errors = Vec::new();
    for url in &urls {
        let raw = match fetch_bytes_once(&agent, url, MAX_MANIFEST_BYTES) {
            Ok(bytes) => bytes,
            Err(err) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
        };
        let manifest = match ReleaseManifest::parse_bytes(&raw) {
            Ok(m) => m,
            Err(err) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
        };
        let sig_url = format!("{url}.sig");
        let verified_key_id = match fetch_bytes_once(&agent, &sig_url, MAX_SIGNATURE_BYTES) {
            Ok(sig_bytes) => match trusted.verify_manifest(&raw, &sig_bytes) {
                Ok(key_id) => Some(key_id),
                Err(err) => {
                    return Err(format!("signature verification failed for {url}: {err}"));
                }
            },
            Err(err) if opts.allow_unsigned => {
                eprintln!("warning: proceeding without signature (--allow-unsigned): {err}");
                None
            }
            Err(err) => {
                errors.push(format!("signature missing at {sig_url}: {err}"));
                continue;
            }
        };
        return Ok(VerifiedManifest {
            manifest,
            source_url: url.clone(),
            verified_key_id,
        });
    }
    Err(format!(
        "could not retrieve a verified release manifest from any mirror: {}",
        errors.join("; ")
    ))
}

/// Download an artifact across mirrors with HTTP `Range` resume support on `.part`.
fn download_artifact_resumable(
    agent: &SyncHttpClient,
    urls: &[String],
    choice: &DownloadChoice,
    dest_path: &Path,
    quiet: bool,
) -> Result<String, String> {
    let part_path = dest_path.with_extension("part");
    let mut errors = Vec::new();

    for url in urls {
        if let Some(src_path) = file_url_to_path(url) {
            if choice.size > 0 {
                match fs::metadata(&src_path) {
                    Ok(meta) if meta.len() > choice.size => {
                        errors.push(format!(
                            "{url}: file size {} exceeds declared size {}",
                            meta.len(),
                            choice.size
                        ));
                        continue;
                    }
                    Err(err) => {
                        errors.push(format!("{url}: {err}"));
                        continue;
                    }
                    Ok(_) => {}
                }
            }
            match fs::copy(&src_path, dest_path) {
                Ok(_) => return Ok(url.clone()),
                Err(err) => {
                    errors.push(format!("{url}: {err}"));
                    continue;
                }
            }
        }

        let existing_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        let resume_from = if existing_len > 0 && existing_len < choice.size {
            existing_len
        } else {
            let _ = fs::remove_file(&part_path);
            0
        };

        let mut req = agent.get(url);
        if resume_from > 0 {
            req = req.header("Range", format!("bytes={resume_from}-"));
        }
        let response = match req.call() {
            Ok(resp) => resp,
            Err(err) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
        };

        let status = response.status();
        let append = status == 206 && resume_from > 0;
        let mut out = match OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&part_path)
        {
            Ok(f) => f,
            Err(err) => return Err(format!("open {}: {err}", part_path.display())),
        };

        let mut downloaded = if append { resume_from } else { 0 };
        let mut reader = response.into_reader();
        let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];
        let mut last_pct = 0u64;
        let mut failed = None;

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let next_total = downloaded.saturating_add(n as u64);
                    if choice.size > 0 && next_total > choice.size {
                        failed = Some(format!(
                            "download from {url} exceeded declared size ({} bytes) for {}",
                            choice.size, choice.file
                        ));
                        break;
                    }
                    if let Err(err) = out.write_all(&buf[..n]) {
                        failed = Some(format!("write {}: {err}", part_path.display()));
                        break;
                    }
                    downloaded = next_total;
                    if !quiet && choice.size > 0 {
                        let pct = (downloaded.saturating_mul(100) / choice.size).min(100);
                        if pct >= last_pct + 10 {
                            last_pct = pct;
                            eprintln!(
                                "  downloading {}: {pct}% ({:.1} / {:.1} MiB)",
                                choice.file,
                                downloaded as f64 / (1024.0 * 1024.0),
                                choice.size as f64 / (1024.0 * 1024.0)
                            );
                        }
                    }
                }
                Err(err) => {
                    failed = Some(format!("stream interrupted from {url}: {err}"));
                    break;
                }
            }
        }
        if let Some(err) = failed {
            drop(out);
            if choice.size > 0 && downloaded > choice.size {
                let _ = fs::remove_file(&part_path);
            }
            errors.push(err);
            continue;
        }
        if choice.size > 0 && downloaded != choice.size {
            drop(out);
            errors.push(format!(
                "download from {url} ended at {downloaded} bytes (expected {})",
                choice.size
            ));
            continue;
        }
        if let Err(err) = out.flush() {
            errors.push(format!("flush: {err}"));
            continue;
        }
        drop(out);
        fs::rename(&part_path, dest_path)
            .map_err(|e| format!("finalize download {}: {e}", dest_path.display()))?;
        return Ok(url.clone());
    }

    Err(format!(
        "failed to download {} from all mirrors: {}",
        choice.file,
        errors.join("; ")
    ))
}

fn cmd_status(opts: &UpdateOptions) -> Result<Value, String> {
    let root = resolve_install_root(opts);
    let store = ReleaseSlotStore::new(&root);
    let state = store.load_or_init_state().map_err(|e| e.to_string())?;
    let active_meta = store.active_slot_metadata();
    let host = HostPlatform::detect();
    let current_version = active_meta
        .as_ref()
        .map(|m| m.version.clone())
        .unwrap_or_else(|| crate::resolve_version(Some(&root)));
    let installed = store.installed_versions();
    let summary = format!(
        "Tofu {} (channel={}, platform={}, mode={}, previous={}, staged={})",
        current_version,
        state.channel.as_str(),
        host.primary_target(),
        if store.is_packaged_install() {
            "release-slot"
        } else {
            "source"
        },
        state.previous_version.as_deref().unwrap_or("none"),
        state.staged_version.as_deref().unwrap_or("none"),
    );
    Ok(json!({
        "ok": true,
        "summary": summary,
        "installRoot": root,
        "packagedInstall": store.is_packaged_install(),
        "currentVersion": current_version,
        "channel": state.channel.as_str(),
        "platform": host.primary_target(),
        "activeVersion": state.active_version,
        "previousVersion": state.previous_version,
        "stagedVersion": state.staged_version,
        "installedVersions": installed,
        "lastRollback": state.last_rollback,
        "activeSlot": active_meta,
    }))
}

fn cmd_check(opts: &UpdateOptions) -> Result<Value, String> {
    let root = resolve_install_root(opts);
    let store = ReleaseSlotStore::new(&root);
    let state = store.load_or_init_state().map_err(|e| e.to_string())?;
    let channel = resolve_channel(opts, state.channel);
    let host = HostPlatform::detect();
    let current_version = store
        .active_slot_metadata()
        .map(|m| m.version)
        .unwrap_or_else(|| crate::resolve_version(Some(&root)));

    let verified = fetch_and_verify_manifest(opts, channel)?;
    let plan = store
        .plan_update(
            &verified.manifest,
            &host,
            &current_version,
            &state.machine_id,
            opts.force,
            opts.version.is_some() && opts.force,
        )
        .map_err(|e| e.to_string())?;

    let (download_bytes, file_name, compression) = match &plan {
        UpdatePlan::FrontendOnly { frontend, .. } => {
            let c = frontend.select(true);
            (c.size, Some(c.file), Some(c.compression.as_str()))
        }
        UpdatePlan::FullRelease { platform, .. } => {
            let c = platform.select(true);
            (c.size, Some(c.file), Some(c.compression.as_str()))
        }
        _ => (0, None, None),
    };

    let update_available = matches!(
        plan,
        UpdatePlan::FrontendOnly { .. } | UpdatePlan::FullRelease { .. }
    );
    let summary = match &plan {
        UpdatePlan::UpToDate { current_version } => {
            format!("Tofu v{current_version} is up to date ({} channel)", channel.as_str())
        }
        UpdatePlan::RolloutDeferred {
            current_version,
            target_version,
            rollout_percent,
        } => format!(
            "Tofu v{target_version} is in staged rollout ({rollout_percent}%); staying on v{current_version} (pass --force to update now)"
        ),
        UpdatePlan::FrontendOnly {
            current_version,
            target_version,
            ..
        } => format!(
            "Fast UI-only update available: v{current_version} -> v{target_version} ({:.2} MiB, zero restart)",
            download_bytes as f64 / (1024.0 * 1024.0)
        ),
        UpdatePlan::FullRelease {
            current_version,
            target_version,
            ..
        } => format!(
            "Update available: v{current_version} -> v{target_version} ({:.1} MiB, Ed25519 verified)",
            download_bytes as f64 / (1024.0 * 1024.0)
        ),
    };

    Ok(json!({
        "ok": true,
        "summary": summary,
        "currentVersion": current_version,
        "latestVersion": verified.manifest.version,
        "tag": verified.manifest.tag,
        "channel": channel.as_str(),
        "platform": host.primary_target(),
        "updateAvailable": update_available,
        "strategy": plan.strategy_name(),
        "requiresRestart": plan.requires_restart(),
        "downloadBytes": download_bytes,
        "artifactFile": file_name,
        "compression": compression,
        "manifestUrl": verified.source_url,
        "signatureVerified": verified.verified_key_id.is_some(),
        "verifiedKeyId": verified.verified_key_id,
        "rolloutPercent": verified.manifest.rollout_percent,
        "rollbackAvailable": state.previous_version.is_some(),
    }))
}

fn server_is_running(root: &Path) -> bool {
    let project = root.to_string_lossy().into_owned();
    let cfg = ctl::CtlConfig::from_environment();
    let mut cfg = cfg;
    cfg.project = PathBuf::from(project);
    let url_res = crate::http_client::request_json(
        &cfg.supervisor_host,
        cfg.supervisor_port,
        "GET",
        "/status",
        None,
        2.0,
    );
    matches!(url_res, Ok(resp) if resp.status == 200 && resp.json.get("running").and_then(Value::as_bool) == Some(true))
}

fn restart_and_verify_health(root: &Path) -> Result<(), String> {
    let project = root.to_string_lossy().into_owned();
    let restart_args = vec![
        "restart".to_owned(),
        "--project".to_owned(),
        project.clone(),
        "--wait".to_owned(),
        "60".to_owned(),
    ];
    if ctl::run(&restart_args) != 0 {
        return Err("managed restart did not report ready".to_owned());
    }
    let health_args = vec![
        "--runtime".to_owned(),
        "--project".to_owned(),
        project,
        "--wait".to_owned(),
        HEALTH_ROLLBACK_WAIT_SECS.to_owned(),
    ];
    if healthcheck::run(&health_args) != 0 {
        return Err("post-update runtime healthcheck failed".to_owned());
    }
    Ok(())
}

fn cmd_apply(opts: &UpdateOptions, stage_only: bool) -> Result<Value, String> {
    let root = resolve_install_root(opts);
    let store = ReleaseSlotStore::new(&root);
    let _lock = store.lock_exclusive().map_err(|e| e.to_string())?;
    let mut state = store.load_or_init_state().map_err(|e| e.to_string())?;
    let channel = resolve_channel(opts, state.channel);
    let host = HostPlatform::detect();
    let current_version = store
        .active_slot_metadata()
        .map(|m| m.version)
        .unwrap_or_else(|| crate::resolve_version(Some(&root)));

    let verified = fetch_and_verify_manifest(opts, channel)?;
    let plan = store
        .plan_update(
            &verified.manifest,
            &host,
            &current_version,
            &state.machine_id,
            opts.force,
            opts.version.is_some() && opts.force,
        )
        .map_err(|e| e.to_string())?;

    match plan {
        UpdatePlan::UpToDate { current_version } => Ok(json!({
            "ok": true,
            "changed": false,
            "strategy": "up_to_date",
            "currentVersion": current_version,
            "summary": format!("Tofu v{current_version} is already up to date."),
        })),
        UpdatePlan::RolloutDeferred {
            current_version,
            target_version,
            rollout_percent,
        } => Ok(json!({
            "ok": true,
            "changed": false,
            "strategy": "rollout_deferred",
            "currentVersion": current_version,
            "targetVersion": target_version,
            "rolloutPercent": rollout_percent,
            "summary": format!("Tofu v{target_version} is at {rollout_percent}% staged rollout; staying on v{current_version} (pass --force to opt in)."),
        })),
        UpdatePlan::FrontendOnly {
            current_version,
            target_version,
            platform_key,
            frontend,
            base_slot,
            ..
        } => {
            let choice = frontend.select(true);
            let urls = verified.manifest.artifact_urls(&choice.file, &opts.mirrors);
            let tmp = tempfile::Builder::new()
                .prefix("tofu-update-fe-")
                .tempdir()
                .map_err(|e| format!("tempdir: {e}"))?;
            let archive_path = tmp.path().join(&choice.file);
            let agent = build_http_agent();
            let mirror_used =
                download_artifact_resumable(&agent, &urls, &choice, &archive_path, opts.json)?;

            store
                .stage_frontend_only_from_archive(
                    &verified.manifest,
                    &platform_key,
                    &base_slot,
                    &archive_path,
                    &choice.sha256,
                    choice.compression,
                    verified.verified_key_id.as_deref(),
                )
                .map_err(|e| e.to_string())?;

            if stage_only {
                state.channel = channel;
                state.staged_version = Some(target_version.clone());
                store.save_state(&state).map_err(|e| e.to_string())?;
                return Ok(json!({
                    "ok": true,
                    "changed": true,
                    "stagedOnly": true,
                    "strategy": "frontend_only",
                    "fromVersion": current_version,
                    "toVersion": target_version,
                    "mirrorUsed": mirror_used,
                    "summary": format!("Staged fast UI-only update v{target_version} (not yet activated)."),
                }));
            }

            let activated = store
                .activate_slot(&target_version)
                .map_err(|e| e.to_string())?;
            let _ = store.prune_old_slots(1);
            Ok(json!({
                "ok": true,
                "changed": true,
                "stagedOnly": false,
                "strategy": "frontend_only",
                "requiresRestart": false,
                "hotReloaded": true,
                "fromVersion": current_version,
                "toVersion": target_version,
                "mirrorUsed": mirror_used,
                "activeVersion": activated.active_version,
                "previousVersion": activated.previous_version,
                "summary": format!("Updated UI assets v{current_version} -> v{target_version} (zero restart needed)."),
            }))
        }
        UpdatePlan::FullRelease {
            current_version,
            target_version,
            platform_key,
            platform,
            storage_engine_changed,
            ..
        } => {
            let choice = platform.select(true);
            let urls = verified.manifest.artifact_urls(&choice.file, &opts.mirrors);
            let tmp = tempfile::Builder::new()
                .prefix("tofu-update-")
                .tempdir()
                .map_err(|e| format!("tempdir: {e}"))?;
            let archive_path = tmp.path().join(&choice.file);
            let agent = build_http_agent();
            let mirror_used =
                download_artifact_resumable(&agent, &urls, &choice, &archive_path, opts.json)?;

            store
                .stage_full_release_from_archive(
                    &verified.manifest,
                    &platform_key,
                    &platform,
                    &archive_path,
                    &choice.sha256,
                    choice.compression,
                    verified.verified_key_id.as_deref(),
                    !opts.no_probe,
                )
                .map_err(|e| e.to_string())?;

            if stage_only {
                state.channel = channel;
                state.staged_version = Some(target_version.clone());
                store.save_state(&state).map_err(|e| e.to_string())?;
                return Ok(json!({
                    "ok": true,
                    "changed": true,
                    "stagedOnly": true,
                    "strategy": "full_release",
                    "fromVersion": current_version,
                    "toVersion": target_version,
                    "mirrorUsed": mirror_used,
                    "summary": format!("Staged verified release v{target_version} (ready for instant switch)."),
                }));
            }

            let storage_backup = if storage_engine_changed {
                store
                    .backup_tofudb_before_upgrade(&current_version, &target_version)
                    .map_err(|e| e.to_string())?
            } else {
                None
            };

            let was_running = !opts.no_restart && server_is_running(&root);
            let activated = store
                .activate_slot(&target_version)
                .map_err(|e| e.to_string())?;

            if was_running {
                if let Err(restart_err) = restart_and_verify_health(&root) {
                    // Watchdog automatic rollback on unhealthy new release!
                    if activated.previous_version.is_none() {
                        return Err(format!(
                            "new release v{target_version} failed post-switch health verification ({restart_err}); no previous release slot available for rollback"
                        ));
                    }
                    if let Err(rb_err) = store.rollback_to_previous(&restart_err) {
                        return Err(format!(
                            "new release v{target_version} failed post-switch health verification ({restart_err}); automatic rollback to v{current_version} failed ({rb_err})"
                        ));
                    }
                    if let Err(rb_health_err) = restart_and_verify_health(&root) {
                        return Err(format!(
                            "new release v{target_version} failed post-switch health verification ({restart_err}); rolled back slot to v{current_version} but recovery healthcheck failed ({rb_health_err})"
                        ));
                    }
                    return Err(format!(
                        "new release v{target_version} failed post-switch health verification ({restart_err}); automatically rolled back to v{current_version}"
                    ));
                }
            }

            let pruned = store.prune_old_slots(1).unwrap_or_default();
            Ok(json!({
                "ok": true,
                "changed": true,
                "stagedOnly": false,
                "strategy": "full_release",
                "requiresRestart": !was_running,
                "restarted": was_running,
                "fromVersion": current_version,
                "toVersion": target_version,
                "mirrorUsed": mirror_used,
                "verifiedKeyId": verified.verified_key_id,
                "storageBackup": storage_backup,
                "activeVersion": activated.active_version,
                "previousVersion": activated.previous_version,
                "prunedSlots": pruned,
                "summary": format!(
                    "Updated Tofu v{current_version} -> v{target_version} (verified={}, {}).",
                    verified.verified_key_id.as_deref().unwrap_or("unsigned"),
                    if was_running { "restarted & healthy" } else { "ready to start" }
                ),
            }))
        }
    }
}

fn cmd_rollback(opts: &UpdateOptions) -> Result<Value, String> {
    let root = resolve_install_root(opts);
    let store = ReleaseSlotStore::new(&root);
    let _lock = store.lock_exclusive().map_err(|e| e.to_string())?;
    let was_running = !opts.no_restart && server_is_running(&root);
    let rolled = store
        .rollback_to_previous("manual operator rollback via `tofu update rollback`")
        .map_err(|e| e.to_string())?;
    if was_running {
        restart_and_verify_health(&root)?;
    }
    let to_version = rolled.active_version.as_deref().unwrap_or("unknown");
    Ok(json!({
        "ok": true,
        "activeVersion": rolled.active_version,
        "lastRollback": rolled.last_rollback,
        "restarted": was_running,
        "summary": format!("Rolled back Tofu to v{to_version}."),
    }))
}

fn cmd_keygen(args: &[String]) -> i32 {
    let mut secret: Option<PathBuf> = None;
    let mut public: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--secret" if i + 1 < args.len() => {
                secret = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--public" if i + 1 < args.len() => {
                public = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "-h" | "--help" => {
                println!("Usage: tofu update keygen --secret <PATH> --public <PATH>");
                return 0;
            }
            other => {
                eprintln!("tofu update keygen: unknown option `{other}`");
                return 2;
            }
        }
    }
    let (Some(secret), Some(public)) = (secret, public) else {
        eprintln!("tofu update keygen: --secret and --public are required");
        return 2;
    };
    let pair = match ReleaseSigningKeypair::generate() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("tofu update keygen: {e}");
            return 1;
        }
    };
    if let Err(e) = pair.save_secret_file(&secret) {
        eprintln!("tofu update keygen: {e}");
        return 1;
    }
    if let Err(e) = pair.save_public_file(&public) {
        eprintln!("tofu update keygen: {e}");
        return 1;
    }
    println!(
        "generated Ed25519 release signing keypair (key_id={}): secret={}, public={}",
        pair.key_id(),
        secret.display(),
        public.display()
    );
    0
}

fn cmd_sign(args: &[String]) -> i32 {
    let mut manifest_path: Option<PathBuf> = None;
    let mut secret_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" if i + 1 < args.len() => {
                manifest_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--secret" if i + 1 < args.len() => {
                secret_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: tofu update sign --manifest <PATH> --secret <PATH> [--out <PATH>]"
                );
                return 0;
            }
            other => {
                eprintln!("tofu update sign: unknown option `{other}`");
                return 2;
            }
        }
    }
    let (Some(manifest_path), Some(secret_path)) = (manifest_path, secret_path) else {
        eprintln!("tofu update sign: --manifest and --secret are required");
        return 2;
    };
    let out_path =
        out_path.unwrap_or_else(|| PathBuf::from(format!("{}.sig", manifest_path.display())));
    let raw = match crate::companion::read_bounded_file_nofollow(&manifest_path, MAX_MANIFEST_BYTES)
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!("tofu update sign: read {}: {e}", manifest_path.display());
            return 1;
        }
    };
    if let Err(e) = ReleaseManifest::parse_bytes(&raw) {
        eprintln!("tofu update sign: {e}");
        return 1;
    }
    let pair = match ReleaseSigningKeypair::load_secret_file(&secret_path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("tofu update sign: {e}");
            return 1;
        }
    };
    let sig = pair.sign_manifest_bytes(&raw);
    let encoded = match serde_json::to_vec_pretty(&sig) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("tofu update sign: serialize signature: {e}");
            return 1;
        }
    };
    if let Err(e) = fs::write(&out_path, encoded) {
        eprintln!("tofu update sign: write {}: {e}", out_path.display());
        return 1;
    }
    println!(
        "signed {} -> {} (key_id={})",
        manifest_path.display(),
        out_path.display(),
        pair.key_id()
    );
    0
}

/// Programmatic fail-closed Ed25519 verification helper shared by `tofu update`
/// and `tofu companion update`.
pub fn verify_manifest_signature_bytes(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    pubkey_override: Option<&Path>,
) -> Result<(ReleaseManifest, String), String> {
    let manifest = ReleaseManifest::parse_bytes(manifest_bytes).map_err(|e| e.to_string())?;
    let env_keys = std::env::var("TOFU_RELEASE_PUBLIC_KEYS").ok();
    let trusted = TrustedReleaseKeys::load_with_overrides(pubkey_override, env_keys.as_deref())
        .map_err(|e| e.to_string())?;
    let key_id = trusted
        .verify_manifest(manifest_bytes, signature_bytes)
        .map_err(|e| e.to_string())?;
    Ok((manifest, key_id))
}

/// Programmatic status check for `tofu companion`.
pub fn status_update_json(project: Option<&Path>) -> Result<Value, String> {
    let opts = UpdateOptions {
        project: project.map(Path::to_path_buf),
        json: true,
        ..UpdateOptions::default()
    };
    cmd_status(&opts)
}

/// Programmatic fail-closed Ed25519 update check for `tofu companion`.
pub fn check_update_json(
    project: Option<&Path>,
    channel: Option<&str>,
    manifest_url: Option<&str>,
    pubkey: Option<&Path>,
) -> Result<Value, String> {
    let parsed_channel = match channel {
        Some(raw) if !raw.trim().is_empty() => Some(
            ReleaseChannel::parse(raw.trim())
                .ok_or_else(|| format!("invalid channel `{raw}` (use stable|beta|nightly)"))?,
        ),
        _ => None,
    };
    let opts = UpdateOptions {
        project: project.map(Path::to_path_buf),
        channel: parsed_channel,
        manifest_url: manifest_url.map(str::to_owned),
        pubkey: pubkey.map(Path::to_path_buf),
        allow_unsigned: false,
        json: true,
        ..UpdateOptions::default()
    };
    cmd_check(&opts)
}

/// Programmatic fail-closed Ed25519 update stage/apply for `tofu companion`.
pub fn apply_update_json(
    project: Option<&Path>,
    channel: Option<&str>,
    manifest_url: Option<&str>,
    pubkey: Option<&Path>,
    stage_only: bool,
    no_restart: bool,
) -> Result<Value, String> {
    let parsed_channel = match channel {
        Some(raw) if !raw.trim().is_empty() => Some(
            ReleaseChannel::parse(raw.trim())
                .ok_or_else(|| format!("invalid channel `{raw}` (use stable|beta|nightly)"))?,
        ),
        _ => None,
    };
    let opts = UpdateOptions {
        project: project.map(Path::to_path_buf),
        channel: parsed_channel,
        manifest_url: manifest_url.map(str::to_owned),
        pubkey: pubkey.map(Path::to_path_buf),
        allow_unsigned: false,
        no_restart,
        json: true,
        ..UpdateOptions::default()
    };
    cmd_apply(&opts, stage_only)
}

/// Programmatic atomic rollback for `tofu companion`.
pub fn rollback_update_json(project: Option<&Path>, no_restart: bool) -> Result<Value, String> {
    let opts = UpdateOptions {
        project: project.map(Path::to_path_buf),
        no_restart,
        json: true,
        ..UpdateOptions::default()
    };
    cmd_rollback(&opts)
}

fn cmd_verify(args: &[String]) -> i32 {
    let mut manifest_path: Option<PathBuf> = None;
    let mut sig_path: Option<PathBuf> = None;
    let mut pubkey_path: Option<PathBuf> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" if i + 1 < args.len() => {
                manifest_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--signature" if i + 1 < args.len() => {
                sig_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--pubkey" if i + 1 < args.len() => {
                pubkey_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: tofu update verify --manifest <PATH> --signature <PATH> [--pubkey <PATH>] [--json]"
                );
                return 0;
            }
            other => {
                eprintln!("tofu update verify: unknown option `{other}`");
                return 2;
            }
        }
    }
    let (Some(manifest_path), Some(sig_path)) = (manifest_path, sig_path) else {
        eprintln!("tofu update verify: --manifest and --signature are required");
        return 2;
    };
    let result = (|| -> Result<(ReleaseManifest, String), ReleaseError> {
        let raw = crate::companion::read_bounded_file_nofollow(&manifest_path, MAX_MANIFEST_BYTES)
            .map_err(|e| ReleaseError::Io(format!("{}: {e}", manifest_path.display())))?;
        let sig = crate::companion::read_bounded_file_nofollow(&sig_path, MAX_SIGNATURE_BYTES)
            .map_err(|e| ReleaseError::Io(format!("{}: {e}", sig_path.display())))?;
        let manifest = ReleaseManifest::parse_bytes(&raw)?;
        let env_keys = std::env::var("TOFU_RELEASE_PUBLIC_KEYS").ok();
        let trusted =
            TrustedReleaseKeys::load_with_overrides(pubkey_path.as_deref(), env_keys.as_deref())?;
        let key_id = trusted.verify_manifest(&raw, &sig)?;
        Ok((manifest, key_id))
    })();
    match result {
        Ok((manifest, key_id)) => {
            if json_out {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": true,
                        "verdict": "verified",
                        "version": manifest.version,
                        "tag": manifest.tag,
                        "channel": manifest.channel.as_str(),
                        "keyId": key_id,
                    }))
                );
            } else {
                println!(
                    "verified release manifest v{} (channel={}, key_id={key_id})",
                    manifest.version,
                    manifest.channel.as_str()
                );
            }
            0
        }
        Err(err) => {
            if json_out {
                println!(
                    "{}",
                    python_pretty(
                        &json!({"ok": false, "verdict": "rejected", "error": err.to_string()})
                    )
                );
            } else {
                eprintln!("tofu update verify: {err}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;
    use tofu_core_utils::self_update::{
        pack_directory_tar, sha256_file_with_len, ArchiveArtifact, ArchiveCompression,
        BinaryDigest, PlatformArtifact, RELEASE_MANIFEST_SCHEMA,
    };

    fn make_exec(path: &Path, body: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn cli_keygen_sign_verify_check_stage_apply_and_rollback_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let mirror_dir = tmp.path().join("mirror");
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&mirror_dir).unwrap();
        fs::create_dir_all(&install_dir).unwrap();

        let secret = tmp.path().join("release-secret.json");
        let pubkey = tmp.path().join("release-public.json");
        assert_eq!(
            run_cli(&[
                "keygen".into(),
                "--secret".into(),
                secret.to_string_lossy().into(),
                "--public".into(),
                pubkey.to_string_lossy().into(),
            ]),
            0
        );

        let host = HostPlatform::detect();
        let platform_key = host.primary_target();

        let publish_release = |ver: &str, ui_body: &str, db_body: &str| {
            let tree = tmp.path().join(format!("tree-{ver}"));
            fs::create_dir_all(tree.join("static/vite/assets")).unwrap();
            fs::create_dir_all(tree.join("contracts")).unwrap();
            fs::write(tree.join("VERSION"), format!("{ver}\n")).unwrap();
            fs::write(tree.join("contracts/storage_v2.json"), "{}\n").unwrap();
            fs::write(
                tree.join("static/vite/manifest.json"),
                r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
            )
            .unwrap();
            fs::write(tree.join("static/vite/assets/main.js"), ui_body).unwrap();
            make_exec(
                &tree.join("bin/tofu"),
                &format!("#!/bin/sh\necho tofu {ver}\n"),
            );
            make_exec(&tree.join("bin/tofu-server"), "#!/bin/sh\necho server\n");
            make_exec(&tree.join("bin/tofu-db"), db_body);

            let mut bins = BTreeMap::new();
            for name in ["tofu", "tofu-server", "tofu-db"] {
                let (sha, size) = sha256_file_with_len(&tree.join("bin").join(name)).unwrap();
                bins.insert(name.to_owned(), BinaryDigest { sha256: sha, size });
            }

            let file_name = format!("tofu-{ver}-{platform_key}.tar.zst");
            let archive_path = mirror_dir.join(&file_name);
            let (sha, size) =
                pack_directory_tar(&tree, &archive_path, ArchiveCompression::Zstd).unwrap();

            let fe_tree = tmp.path().join(format!("fe-{ver}"));
            fs::create_dir_all(fe_tree.join("static/vite/assets")).unwrap();
            fs::write(
                fe_tree.join("static/vite/manifest.json"),
                r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
            )
            .unwrap();
            fs::write(fe_tree.join("static/vite/assets/main.js"), ui_body).unwrap();
            let fe_file = format!("tofu-frontend-{ver}.tar.zst");
            let (fe_sha, fe_size) = pack_directory_tar(
                &fe_tree,
                &mirror_dir.join(&fe_file),
                ArchiveCompression::Zstd,
            )
            .unwrap();

            let manifest = ReleaseManifest {
                schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
                version: ver.to_owned(),
                tag: format!("v{ver}"),
                channel: ReleaseChannel::Stable,
                published_at: "2026-12-12T05:00:00Z".to_owned(),
                git_commit: None,
                min_supported_version: None,
                rollout_percent: 100,
                notes_url: None,
                mirrors: vec![format!("file://{}", mirror_dir.display())],
                components: BTreeMap::from([(
                    "frontend".to_owned(),
                    ArchiveArtifact {
                        file: fe_file,
                        sha256: fe_sha,
                        size: fe_size,
                        compression: ArchiveCompression::Zstd,
                        fallback_file: None,
                        fallback_sha256: None,
                        fallback_size: None,
                        fallback_compression: None,
                    },
                )]),
                platforms: BTreeMap::from([(
                    platform_key.clone(),
                    PlatformArtifact {
                        file: file_name,
                        sha256: sha,
                        size,
                        compression: ArchiveCompression::Zstd,
                        fallback_file: None,
                        fallback_sha256: None,
                        fallback_size: None,
                        fallback_compression: None,
                        min_glibc: None,
                        binaries: bins,
                    },
                )]),
            };
            let manifest_path = mirror_dir.join("release-manifest.json");
            fs::write(
                &manifest_path,
                serde_json::to_vec_pretty(&manifest).unwrap(),
            )
            .unwrap();
            assert_eq!(
                run_cli(&[
                    "sign".into(),
                    "--manifest".into(),
                    manifest_path.to_string_lossy().into(),
                    "--secret".into(),
                    secret.to_string_lossy().into(),
                ]),
                0
            );
            manifest_path
        };

        // 1. Publish and verify 1.0.0, then install via `tofu update apply`.
        let m1_path = publish_release("1.0.0", "console.log('v1');", "#!/bin/sh\necho db1\n");
        let sig_path = PathBuf::from(format!("{}.sig", m1_path.display()));
        assert_eq!(
            run_cli(&[
                "verify".into(),
                "--manifest".into(),
                m1_path.to_string_lossy().into(),
                "--signature".into(),
                sig_path.to_string_lossy().into(),
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
            ]),
            0
        );
        let manifest_url = format!("file://{}", m1_path.display());
        assert_eq!(
            run_cli(&[
                "apply".into(),
                "--project".into(),
                install_dir.to_string_lossy().into(),
                "--manifest-url".into(),
                manifest_url.clone(),
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
                "--no-restart".into(),
            ]),
            0
        );
        assert_eq!(
            fs::read_to_string(install_dir.join("VERSION"))
                .unwrap()
                .trim(),
            "1.0.0"
        );

        // 2. Publish 1.1.0, stage it, then activate, then rollback to 1.0.0!
        let _ = publish_release("1.1.0", "console.log('v2');", "#!/bin/sh\necho db2\n");
        assert_eq!(
            run_cli(&[
                "stage".into(),
                "--project".into(),
                install_dir.to_string_lossy().into(),
                "--manifest-url".into(),
                manifest_url.clone(),
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
            ]),
            0
        );
        // Active version is still 1.0.0 after stage-only.
        assert_eq!(
            fs::read_to_string(install_dir.join("VERSION"))
                .unwrap()
                .trim(),
            "1.0.0"
        );
        // Apply activates 1.1.0.
        assert_eq!(
            run_cli(&[
                "apply".into(),
                "--project".into(),
                install_dir.to_string_lossy().into(),
                "--manifest-url".into(),
                manifest_url,
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
                "--no-restart".into(),
            ]),
            0
        );
        assert_eq!(
            fs::read_to_string(install_dir.join("VERSION"))
                .unwrap()
                .trim(),
            "1.1.0"
        );
        // Instant rollback returns to 1.0.0!
        assert_eq!(
            run_cli(&[
                "rollback".into(),
                "--project".into(),
                install_dir.to_string_lossy().into(),
                "--no-restart".into(),
            ]),
            0
        );
        assert_eq!(
            fs::read_to_string(install_dir.join("VERSION"))
                .unwrap()
                .trim(),
            "1.0.0"
        );
    }

    #[test]
    fn ed25519_verification_rejects_tampered_manifest_and_untrusted_key() {
        let tmp = TempDir::new().unwrap();
        let secret_a = tmp.path().join("key-a-secret.json");
        let pubkey_a = tmp.path().join("key-a-public.json");
        let secret_b = tmp.path().join("key-b-secret.json");
        let pubkey_b = tmp.path().join("key-b-public.json");
        assert_eq!(
            run_cli(&[
                "keygen".into(),
                "--secret".into(),
                secret_a.to_string_lossy().into(),
                "--public".into(),
                pubkey_a.to_string_lossy().into(),
            ]),
            0
        );
        assert_eq!(
            run_cli(&[
                "keygen".into(),
                "--secret".into(),
                secret_b.to_string_lossy().into(),
                "--public".into(),
                pubkey_b.to_string_lossy().into(),
            ]),
            0
        );

        let host = HostPlatform::detect();
        let platform_key = host.primary_target();
        let manifest = ReleaseManifest {
            schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
            version: "2.0.0".to_owned(),
            tag: "v2.0.0".to_owned(),
            channel: ReleaseChannel::Stable,
            published_at: "2026-12-16T00:00:00Z".to_owned(),
            git_commit: None,
            min_supported_version: None,
            rollout_percent: 100,
            notes_url: None,
            mirrors: vec![format!("file://{}", tmp.path().display())],
            components: BTreeMap::new(),
            platforms: BTreeMap::from([(
                platform_key.clone(),
                PlatformArtifact {
                    file: format!("tofu-2.0.0-{platform_key}.tar.zst"),
                    sha256: "a".repeat(64),
                    size: 1234,
                    compression: ArchiveCompression::Zstd,
                    fallback_file: None,
                    fallback_sha256: None,
                    fallback_size: None,
                    fallback_compression: None,
                    min_glibc: None,
                    binaries: BTreeMap::new(),
                },
            )]),
        };
        let manifest_path = tmp.path().join("release-manifest.json");
        let raw = serde_json::to_vec_pretty(&manifest).unwrap();
        fs::write(&manifest_path, &raw).unwrap();
        assert_eq!(
            run_cli(&[
                "sign".into(),
                "--manifest".into(),
                manifest_path.to_string_lossy().into(),
                "--secret".into(),
                secret_a.to_string_lossy().into(),
            ]),
            0
        );
        let sig_path = PathBuf::from(format!("{}.sig", manifest_path.display()));
        let sig_bytes = fs::read(&sig_path).unwrap();

        // Valid signature passes with key A.
        let (verified, key_id) = verify_manifest_signature_bytes(&raw, &sig_bytes, Some(&pubkey_a))
            .expect("matching Ed25519 key verifies");
        assert_eq!(verified.version, "2.0.0");
        assert!(!key_id.is_empty());

        // Untrusted key B fails closed.
        assert!(
            verify_manifest_signature_bytes(&raw, &sig_bytes, Some(&pubkey_b)).is_err(),
            "manifest signed by key A must fail verification under key B"
        );

        // Tampered manifest bytes fail closed under key A.
        let tampered = String::from_utf8(raw.clone())
            .unwrap()
            .replace("2.0.0", "2.0.1");
        assert!(
            verify_manifest_signature_bytes(tampered.as_bytes(), &sig_bytes, Some(&pubkey_a))
                .is_err(),
            "tampered manifest must fail Ed25519 verification"
        );

        // Programmatic `check_update_json` also fails closed on tampered file:// manifest.
        fs::write(&manifest_path, tampered.as_bytes()).unwrap();
        let manifest_url = format!("file://{}", manifest_path.display());
        let err = check_update_json(
            Some(tmp.path()),
            Some("stable"),
            Some(&manifest_url),
            Some(&pubkey_a),
        )
        .unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("signature"),
            "expected signature verification error, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn w30_update_file_reads_reject_symlink_fifo_and_oversized() {
        let tmp = TempDir::new().unwrap();
        let secret = tmp.path().join("key.sec");
        let pubkey = tmp.path().join("key.pub");
        assert_eq!(
            run_cli(&[
                "keygen".into(),
                "--secret".into(),
                secret.to_string_lossy().into(),
                "--public".into(),
                pubkey.to_string_lossy().into(),
            ]),
            0
        );
        let platform_key = HostPlatform::detect().primary_target();
        let manifest = ReleaseManifest {
            schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
            version: "2.0.0".to_owned(),
            tag: "v2.0.0".to_owned(),
            channel: ReleaseChannel::Stable,
            published_at: "2026-12-16T00:00:00Z".to_owned(),
            git_commit: None,
            min_supported_version: None,
            rollout_percent: 100,
            notes_url: None,
            mirrors: vec![format!("file://{}", tmp.path().display())],
            components: BTreeMap::new(),
            platforms: BTreeMap::from([(
                platform_key.clone(),
                PlatformArtifact {
                    file: format!("tofu-2.0.0-{platform_key}.tar.zst"),
                    sha256: "a".repeat(64),
                    size: 1234,
                    compression: ArchiveCompression::Zstd,
                    fallback_file: None,
                    fallback_sha256: None,
                    fallback_size: None,
                    fallback_compression: None,
                    min_glibc: None,
                    binaries: BTreeMap::new(),
                },
            )]),
        };
        let manifest_path = tmp.path().join("manifest.json");
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let sig_path = tmp.path().join("manifest.json.sig");
        assert_eq!(
            run_cli(&[
                "sign".into(),
                "--manifest".into(),
                manifest_path.to_string_lossy().into(),
                "--secret".into(),
                secret.to_string_lossy().into(),
                "--out".into(),
                sig_path.to_string_lossy().into(),
            ]),
            0
        );

        let manifest_link = tmp.path().join("manifest-link.json");
        let sig_link = tmp.path().join("sig-link.json");
        std::os::unix::fs::symlink(&manifest_path, &manifest_link).unwrap();
        std::os::unix::fs::symlink(&sig_path, &sig_link).unwrap();

        let agent = build_http_agent();
        let sym_err = fetch_bytes_once(
            &agent,
            &format!("file://{}", manifest_link.display()),
            64 * 1024,
        )
        .unwrap_err();
        assert!(sym_err.contains("symlink"), "{sym_err}");

        let fifo = tmp.path().join("pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let fifo_url = format!("file://{}", fifo.display());
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(fetch_bytes_once(&build_http_agent(), &fifo_url, 64));
        });
        let fifo_res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("fetch_bytes_once blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert!(fifo_res.is_err());

        let over = tmp.path().join("over.bin");
        fs::File::create(&over).unwrap().set_len(65).unwrap();
        assert!(
            fetch_bytes_once(&agent, &format!("file://{}", over.display()), 64)
                .unwrap_err()
                .contains("exceeds")
        );

        let out_sig = tmp.path().join("out.sig");
        assert_eq!(
            run_cli(&[
                "sign".into(),
                "--manifest".into(),
                manifest_link.to_string_lossy().into(),
                "--secret".into(),
                secret.to_string_lossy().into(),
                "--out".into(),
                out_sig.to_string_lossy().into(),
            ]),
            1
        );
        let huge_manifest = tmp.path().join("huge.json");
        fs::File::create(&huge_manifest)
            .unwrap()
            .set_len(MAX_MANIFEST_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            run_cli(&[
                "sign".into(),
                "--manifest".into(),
                huge_manifest.to_string_lossy().into(),
                "--secret".into(),
                secret.to_string_lossy().into(),
                "--out".into(),
                out_sig.to_string_lossy().into(),
            ]),
            1
        );
        assert_eq!(
            run_cli(&[
                "verify".into(),
                "--manifest".into(),
                manifest_link.to_string_lossy().into(),
                "--signature".into(),
                sig_path.to_string_lossy().into(),
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
            ]),
            1
        );
        assert_eq!(
            run_cli(&[
                "verify".into(),
                "--manifest".into(),
                manifest_path.to_string_lossy().into(),
                "--signature".into(),
                sig_link.to_string_lossy().into(),
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
            ]),
            1
        );
        let huge_sig = tmp.path().join("huge.sig");
        fs::File::create(&huge_sig)
            .unwrap()
            .set_len(MAX_SIGNATURE_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            run_cli(&[
                "verify".into(),
                "--manifest".into(),
                manifest_path.to_string_lossy().into(),
                "--signature".into(),
                huge_sig.to_string_lossy().into(),
                "--pubkey".into(),
                pubkey.to_string_lossy().into(),
            ]),
            1
        );
    }
}
