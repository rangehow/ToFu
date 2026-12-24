//! End-to-end behavioral verification for all W2B wired domain tools:
//! 1. Motion Video pipeline tools (5 new + 3 existing)
//! 2. Slide & Video conversational edit tools (6) + `slides_qa` `review_context`
//! 3. Paper tools (8 new + `paper_build` advertisement + upgraded `paper_read` / `paper_write` / `paper_review`)
//! 4. Browser tools (`browser_close_tab` alias + 8 missing tools)
//! 5. `produce_report` dual-schema support, `integration_submit`, `update_search_settings`,
//!    and upgraded `DomainCli` ops (`knowledge_upsert`, `skills_manage`, `orchestration_plan`,
//!    `orchestration_run`, `translate_text`).

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, PipeWriter, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use tofu_browser::bridge::{BridgePort, BrowserBridge};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::ToolPort;
use tofu_core_rs::engine::tools::browser::BrowserTools;
use tofu_core_rs::engine::tools::registry::{
    builtin_tool_schemas, effect_class_for_tool, route_for_tool, ToolRoute,
};
use tofu_core_rs::engine::tools::surface::{
    all_tool_specifications_ref, deferred_deliverable_tool_specs, is_direct_execution_tool,
};
use tofu_core_rs::engine::tools::{DomainCliPool, DomainKind, ProductionToolPort, SessionRole};
use tofu_core_rs::engine::types::{EffectClass, ToolCall, ToolRun};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;

fn unique_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tofu-w2b-{tag}-{}-{n}-{ts}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct IsolatedTofuDb {
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn start(db_dir: &Path) -> Self {
        if !db_dir.exists() {
            drop(Engine::initialize(db_dir).unwrap());
        }
        let config =
            DaemonConfig::new(db_dir, OWNER_ID, Some(TENANT_ID), &mut AUTH_SECRET.to_vec())
                .unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn call_port(port: &ProductionToolPort, name: &str, args: Value) -> ToolRun {
    static CALL_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    port.run(
        &ToolCall {
            id: format!("call-{name}-{seq}"),
            name: name.to_owned(),
            arguments: args.to_string(),
        },
        &CancelToken::new(),
    )
}

fn expect_json_ok(run: ToolRun, label: &str) -> Value {
    match run {
        ToolRun::Finished {
            output,
            is_error: false,
        } => serde_json::from_str(&output)
            .unwrap_or_else(|e| panic!("{label}: invalid JSON ({e}): {output}")),
        other => panic!("{label}: expected ok ToolRun::Finished, got {other:?}"),
    }
}

fn expect_error_text(run: ToolRun, label: &str) -> String {
    match run {
        ToolRun::Finished {
            output,
            is_error: true,
        } => output,
        ToolRun::RefusedBeforeEntry { reason } => reason,
        other => panic!("{label}: expected error/refusal, got {other:?}"),
    }
}

/// Build a tiny valid single-page PDF containing `text` (for `tofu_paper::pdf_text::extract_pdf_text`).
fn build_minimal_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
    let mut pdf = Vec::new();
    let mut offsets = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let objs = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_owned(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n".to_owned(),
        format!("4 0 obj\n<< /Length {} >>\nstream\n{stream}\nendstream\nendobj\n", stream.len()),
        "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_owned(),
    ];
    for obj in &objs {
        offsets.push(pdf.len());
        pdf.extend_from_slice(obj.as_bytes());
    }
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

/// Build a minimal valid POSIX ustar `.tar.gz` archive containing `(path, bytes)` entries.
fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in entries {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_oct.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let chk_str = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(chk_str.as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.resize(tar.len() + (512 - rem), 0);
        }
    }
    tar.resize(tar.len() + 1024, 0);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

fn spawn_one_shot_http_server(
    responses: Vec<(u16, &'static str, Vec<u8>)>,
) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut seen_paths = Vec::new();
        for (status, content_type, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("").to_owned();
            seen_paths.push(first);
            let reason = match status {
                200 => "OK",
                403 => "Forbidden",
                404 => "Not Found",
                _ => "Error",
            };
            let header = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
        seen_paths
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[test]
fn registry_surface_and_role_policies_cover_every_newly_wired_tool() {
    let schemas = builtin_tool_schemas();
    let surface_all = all_tool_specifications_ref();
    let deferred_specs = deferred_deliverable_tool_specs(SessionRole::Unspecified);
    let deferred_names: HashSet<&str> = deferred_specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();
    let lead_read_specs = deferred_deliverable_tool_specs(SessionRole::ProjectCoordinatorL1);
    let lead_read_names: HashSet<&str> = lead_read_specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();

    let expected_routes: &[(&str, ToolRoute, EffectClass)] = &[
        // Motion Video (5 new)
        (
            "motion_video_render",
            ToolRoute::Native,
            EffectClass::Mutating,
        ),
        (
            "motion_video_probe",
            ToolRoute::Native,
            EffectClass::ReadOnly,
        ),
        (
            "motion_video_concat",
            ToolRoute::Native,
            EffectClass::Mutating,
        ),
        (
            "motion_video_narrate",
            ToolRoute::Native,
            EffectClass::Mutating,
        ),
        ("motion_video_mux", ToolRoute::Native, EffectClass::Mutating),
        // Slide & Video conversational edits (6)
        (
            "edit_slides",
            ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "edit_slides",
            },
            EffectClass::Mutating,
        ),
        (
            "patch_slides",
            ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "patch_slides",
            },
            EffectClass::Mutating,
        ),
        (
            "restyle_slides",
            ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "restyle_slides",
            },
            EffectClass::Mutating,
        ),
        (
            "revert_slides",
            ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "revert_slides",
            },
            EffectClass::Mutating,
        ),
        (
            "edit_video",
            ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "edit_video",
            },
            EffectClass::Mutating,
        ),
        (
            "revert_video",
            ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "revert_video",
            },
            EffectClass::Mutating,
        ),
        // Paper tools (8 new + paper_build + alias)
        ("paper_build", ToolRoute::Native, EffectClass::Mutating),
        (
            "paper_check",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_check",
            },
            EffectClass::ReadOnly,
        ),
        (
            "paper_citation_audit",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_citation_audit",
            },
            EffectClass::ReadOnly,
        ),
        (
            "paper_cite_audit",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_citation_audit",
            },
            EffectClass::ReadOnly,
        ),
        (
            "paper_cite_insert",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_cite_insert",
            },
            EffectClass::Mutating,
        ),
        (
            "paper_cite_search",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_cite_search",
            },
            EffectClass::ReadOnly,
        ),
        (
            "paper_import_arxiv",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_import_arxiv",
            },
            EffectClass::Mutating,
        ),
        (
            "paper_layout",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_layout",
            },
            EffectClass::ReadOnly,
        ),
        (
            "paper_propose_edits",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_propose_edits",
            },
            EffectClass::ReadOnly,
        ),
        (
            "paper_scaffold",
            ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_scaffold",
            },
            EffectClass::ReadOnly,
        ),
        // Browser tools (9)
        (
            "browser_close_tab",
            ToolRoute::Browser,
            EffectClass::Mutating,
        ),
        ("browser_check", ToolRoute::Browser, EffectClass::Mutating),
        (
            "browser_devtools",
            ToolRoute::Browser,
            EffectClass::Mutating,
        ),
        (
            "browser_get_cookies",
            ToolRoute::Browser,
            EffectClass::ReadOnly,
        ),
        (
            "browser_get_history",
            ToolRoute::Browser,
            EffectClass::ReadOnly,
        ),
        (
            "browser_preview_page",
            ToolRoute::Browser,
            EffectClass::ReadOnly,
        ),
        (
            "browser_research_page",
            ToolRoute::Browser,
            EffectClass::ReadOnly,
        ),
        ("browser_site", ToolRoute::Browser, EffectClass::Mutating),
        (
            "browser_download_url_to_server",
            ToolRoute::Browser,
            EffectClass::Mutating,
        ),
        // Integration + settings
        (
            "integration_submit",
            ToolRoute::Native,
            EffectClass::Mutating,
        ),
        (
            "update_search_settings",
            ToolRoute::Storage,
            EffectClass::Mutating,
        ),
    ];

    for (name, route, effect) in expected_routes {
        assert_eq!(
            route_for_tool(name).as_ref(),
            Some(route),
            "route for {name}"
        );
        assert_eq!(effect_class_for_tool(name), *effect, "effect for {name}");
        if *name != "paper_cite_audit" {
            assert!(
                schemas.contains_key(*name),
                "builtin_tool_schemas missing {name}"
            );
            assert!(
                surface_all.contains_key(*name),
                "surface::all_tool_specifications missing {name}"
            );
        }
    }

    // Verify paper_build and newly wired deliverables are discoverable in deferred catalog.
    for tool in [
        "paper_build",
        "paper_check",
        "paper_citation_audit",
        "paper_cite_insert",
        "paper_cite_search",
        "paper_import_arxiv",
        "paper_layout",
        "paper_propose_edits",
        "paper_scaffold",
        "motion_video_render",
        "motion_video_probe",
        "motion_video_concat",
        "motion_video_narrate",
        "motion_video_mux",
        "edit_slides",
        "revert_slides",
        "edit_video",
        "revert_video",
        "browser_preview_page",
        "browser_download_url_to_server",
        "update_search_settings",
    ] {
        assert!(
            deferred_names.contains(tool),
            "deferred deliverable catalog missing {tool}"
        );
    }

    // Read-only paper & motion tools are visible to Leads; mutating tools are blocked as direct execution.
    for lead_tool in [
        "paper_check",
        "paper_citation_audit",
        "paper_cite_search",
        "paper_layout",
        "paper_propose_edits",
        "paper_scaffold",
        "motion_video_probe",
        "browser_preview_page",
    ] {
        assert!(
            lead_read_names.contains(lead_tool),
            "Lead missing {lead_tool}"
        );
        assert!(!is_direct_execution_tool(lead_tool));
    }
    for mutating in [
        "paper_build",
        "paper_cite_insert",
        "paper_import_arxiv",
        "motion_video_render",
        "motion_video_concat",
        "motion_video_narrate",
        "motion_video_mux",
        "edit_slides",
        "revert_slides",
        "edit_video",
        "revert_video",
        "integration_submit",
    ] {
        assert!(
            is_direct_execution_tool(mutating),
            "{mutating} must be marked direct-execution"
        );
    }
}

#[test]
fn motion_video_pipeline_tools_validate_gates_contracts_and_confinement() {
    let ws = unique_dir("motion-video");
    let port = ProductionToolPort::new(ws.clone(), OWNER_ID, "mv-task", None, None);

    // 1. motion_video_env_check
    let env_res = expect_json_ok(
        call_port(&port, "motion_video_env_check", json!({})),
        "motion_video_env_check",
    );
    assert_eq!(env_res["cinema_pure_rust_ready"], true);
    assert!(env_res.get("hyperframes").is_some());
    assert!(env_res.get("chromium").is_some());

    // 2. motion_video_storyboard_check with catalog {srt_path, scenes_path, tolerance}
    let srt_body = "\
1
00:00:00,000 --> 00:00:03,000
Opening scene explains the architecture.

2
00:00:03,000 --> 00:00:06,500
Second scene shows measured latency gains.
";
    fs::write(ws.join("script.srt"), srt_body).unwrap();
    fs::write(
        ws.join("scenes.json"),
        serde_json::to_string_pretty(&json!([
            {"id": "scene-001", "start": 0.0, "end": 3.0, "text": "Opening scene explains the architecture."},
            {"id": "scene-002", "start": 3.0, "end": 6.5, "text": "Second scene shows measured latency gains."}
        ]))
        .unwrap(),
    )
    .unwrap();

    let sb_ok = expect_json_ok(
        call_port(
            &port,
            "motion_video_storyboard_check",
            json!({"srt_path": "script.srt", "scenes_path": "scenes.json", "tolerance": 0.1}),
        ),
        "storyboard_check ok",
    );
    assert_eq!(sb_ok["ok"], true);
    assert_eq!(sb_ok["srt_entries"], 2);
    assert_eq!(sb_ok["srt_skipped"], 0);
    assert_eq!(sb_ok["storyboard_findings"].as_array().unwrap().len(), 0);

    // Gap in scenes -> storyboard_check reports real findings!
    fs::write(
        ws.join("scenes_bad.json"),
        serde_json::to_string_pretty(&json!([
            {"id": "scene-001", "start": 0.0, "end": 2.0, "text": "Short."},
            {"id": "scene-002", "start": 4.0, "end": 6.5, "text": "Gap!"}
        ]))
        .unwrap(),
    )
    .unwrap();
    let sb_bad = expect_json_ok(
        call_port(
            &port,
            "motion_video_storyboard_check",
            json!({"srt_path": "script.srt", "scenes_path": "scenes_bad.json", "tolerance": 0.1}),
        ),
        "storyboard_check gap",
    );
    assert_eq!(sb_bad["ok"], false);
    assert!(
        !sb_bad["storyboard_findings"].as_array().unwrap().is_empty(),
        "expected gap finding: {sb_bad}"
    );

    // Path confinement escape must fail
    let esc_err = expect_error_text(
        call_port(
            &port,
            "motion_video_storyboard_check",
            json!({"srt_path": "../escape.srt", "scenes_path": "scenes.json"}),
        ),
        "storyboard escape",
    );
    assert!(
        esc_err.contains("escape")
            || esc_err.contains("outside")
            || esc_err.contains("confinement"),
        "unexpected error: {esc_err}"
    );

    // 3. motion_video_check + motion_video_render static composition & continuity gates
    let scene_dir = ws.join("scenes/scene-001");
    fs::create_dir_all(&scene_dir).unwrap();
    fs::write(
        scene_dir.join("index.html"),
        r#"<!doctype html><html><body data-composition-id="scene-001" data-width="1080" data-height="1920" data-fps="30" data-duration="3"><div><h1>ToFu Studio</h1></div><script>window.__timelines = window.__timelines || {}; window.__timelines['scene-001'] = {};</script></body></html>"#,
    )
    .unwrap();
    let check_ok = expect_json_ok(
        call_port(
            &port,
            "motion_video_check",
            json!({"project_dir": "scenes/scene-001"}),
        ),
        "motion_video_check",
    );
    assert_eq!(check_ok["ok"], true, "{check_ok}");
    assert_eq!(check_ok["continuity"]["present"], false);

    // Unverified continuity.json must block motion_video_render fail-closed!
    fs::write(
        scene_dir.join("continuity.json"),
        json!({"handoffs": [{"from": "beat-1", "to": "beat-2"}], "verified": false}).to_string(),
    )
    .unwrap();
    let render_cont_err = expect_error_text(
        call_port(
            &port,
            "motion_video_render",
            json!({"project_dir": "scenes/scene-001", "output": "out/scene-001.mp4", "quality": "draft", "fps": 30}),
        ),
        "render unverified continuity",
    );
    assert!(
        render_cont_err.contains("continuity_failure"),
        "expected continuity_failure, got: {render_cont_err}"
    );

    // Invalid quality / fps rejected before entry
    let bad_fps = expect_error_text(
        call_port(
            &port,
            "motion_video_render",
            json!({"project_dir": "scenes/scene-001", "output": "out/s.mp4", "fps": 45}),
        ),
        "render bad fps",
    );
    assert!(bad_fps.contains("fps must be 24, 30, or 60"), "{bad_fps}");

    // 4. motion_video_narrate writes alignment manifest + SRT and degrades gracefully when no TTS bound
    let narrate = expect_json_ok(
        call_port(
            &port,
            "motion_video_narrate",
            json!({"scenes_path": "scenes.json", "out_dir": "audio", "alignment": "loose", "voice": "nova"}),
        ),
        "motion_video_narrate degraded",
    );
    assert_eq!(narrate["ok"], false);
    assert_eq!(narrate["degraded"], true);
    assert_eq!(narrate["contract"]["voice"], "nova");
    assert_eq!(narrate["contract"]["alignment"], "loose");
    assert_eq!(narrate["entries"].as_array().unwrap().len(), 2);
    assert!(ws.join("audio/narration_manifest.json").is_file());
    assert!(ws.join("audio/narration.srt").is_file());

    // 5. motion_video_concat rejects invalid transitions (> 0.8s ceiling) & missing files
    fs::write(ws.join("clip1.mp4"), b"dummy1").unwrap();
    fs::write(ws.join("clip2.mp4"), b"dummy2").unwrap();
    let bad_trans = expect_error_text(
        call_port(
            &port,
            "motion_video_concat",
            json!({
                "inputs": ["clip1.mp4", "clip2.mp4"],
                "output": "final.mp4",
                "transitions": [{"duration_s": 1.5, "ffmpeg": "fade"}]
            }),
        ),
        "concat overlap > 0.8s",
    );
    assert!(
        bad_trans.contains("0.8s overlap ceiling"),
        "expected 0.8s ceiling error, got: {bad_trans}"
    );

    // 6. motion_video_probe rejects missing file & escapes; motion_video_mux rejects missing audio/plan
    let probe_missing = expect_error_text(
        call_port(&port, "motion_video_probe", json!({"path": "nope.mp4"})),
        "probe missing",
    );
    assert!(probe_missing.contains("not found"), "{probe_missing}");

    let mux_missing_audio = expect_error_text(
        call_port(
            &port,
            "motion_video_mux",
            json!({"video": "clip1.mp4", "output": "muxed.mp4"}),
        ),
        "mux missing audio/plan",
    );
    assert!(
        mux_missing_audio.contains("requires either 'audio' or 'audio_plan_path'"),
        "{mux_missing_audio}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn slides_and_video_conversational_edit_tools_execute_real_revisions_and_reverts() {
    let ws = unique_dir("slides-video-edits");
    let pool = DomainCliPool::new();
    let port = ProductionToolPort::new(ws.clone(), OWNER_ID, "edit-task", None, None)
        .with_domain_cli(Arc::clone(&pool));

    // 1. Produce editable 2-slide PPTX deck
    let produced = expect_json_ok(
        call_port(
            &port,
            "produce_slides",
            json!({
                "out_path": "slides/deck.pptx",
                "title": "ToFu Architecture",
                "theme_preset": "midnight_tech",
                "slides": [
                    {
                        "layout": "cover",
                        "title": "ToFu Architecture",
                        "subtitle": "Pure Rust Execution Stack",
                        "notes": "Original cover script."
                    },
                    {
                        "layout": "kpi_grid",
                        "title": "Performance Metrics",
                        "metrics": [
                            {"value": "40", "label": "Crates", "delta": "100% Rust"},
                            {"value": "0", "label": "FFI Bridges", "delta": "Clean"}
                        ],
                        "notes": "Original metrics script."
                    }
                ]
            }),
        ),
        "produce_slides",
    );
    assert_eq!(produced["ok"], true);
    assert_eq!(produced["theme_preset"], "midnight_tech");

    // 2. slides_qa includes structured `review_context` from `slides::review_context`!
    let qa = expect_json_ok(
        call_port(
            &port,
            "slides_qa",
            json!({"path": "slides/deck.pptx", "expected_pages": 2, "page": 1, "request": "Verify cover text"}),
        ),
        "slides_qa with review_context",
    );
    assert_eq!(qa["ok"], true);
    assert_eq!(qa["review_context"]["deck_title"], "ToFu Architecture");
    assert_eq!(qa["review_context"]["deck_page_count"], 2);
    assert_eq!(qa["review_context"]["page"], 1);
    assert!(qa["review_context"]["authored_page_text"]["texts"]
        .as_array()
        .is_some_and(|t| !t.is_empty()));

    // 3. patch_slides snapshots v1 before patching
    let patched = expect_json_ok(
        call_port(
            &port,
            "patch_slides",
            json!({"path": "slides/deck.pptx", "page": 1, "notes": "Patched cover script."}),
        ),
        "patch_slides",
    );
    assert_eq!(patched["ok"], true);
    assert_eq!(patched["versions"][0]["version"], 1);

    // 4. restyle_slides supports catalog `theme_id` alias + snapshots v2 + inline manifest mode
    let restyled = expect_json_ok(
        call_port(
            &port,
            "restyle_slides",
            json!({"path": "slides/deck.pptx", "theme_id": "executive_navy"}),
        ),
        "restyle_slides theme_id",
    );
    assert_eq!(restyled["ok"], true);
    assert_eq!(restyled["theme_preset"], "executive_navy");
    assert_eq!(restyled["versions"][0]["version"], 2);

    let inline_restyle = expect_json_ok(
        call_port(
            &port,
            "restyle_slides",
            json!({
                "manifest": {"title": "Inline", "theme": {"colors": {"bg": "#FFFFFF"}}},
                "theme_id": "obsidian_gold",
                "colors": {"accent": "#D4AF37"}
            }),
        ),
        "restyle_slides inline manifest",
    );
    assert_eq!(inline_restyle["ok"], true);
    assert_eq!(
        inline_restyle["manifest"]["theme"]["colors"]["accent"],
        "#D4AF37"
    );

    // 5. edit_slides applies structured edit, snapshots v3, returns review_context & pptx_qa
    let edited = expect_json_ok(
        call_port(
            &port,
            "edit_slides",
            json!({
                "path": "slides/deck.pptx",
                "page": 2,
                "instruction": "Update KPI heading",
                "title": "Measured Throughput",
                "notes": "Updated page 2 script."
            }),
        ),
        "edit_slides",
    );
    assert_eq!(edited["ok"], true);
    assert_eq!(edited["applied"], true);
    assert_eq!(edited["edited_pages"], json!([2]));
    assert_eq!(edited["versions"][0]["version"], 3);
    assert_eq!(edited["pptx_qa"]["ok"], true);
    assert_eq!(edited["review_context"]["page"], 2);

    // edit_slides with bare instruction (no ops/fields) refuses honestly with element list
    let bare_err = expect_error_text(
        call_port(
            &port,
            "edit_slides",
            json!({"path": "slides/deck.pptx", "page": 1, "instruction": "make it cooler"}),
        ),
        "edit_slides bare instruction",
    );
    assert!(bare_err.contains("review_context"), "{bare_err}");

    // 6. revert_slides restores version 1 (original midnight_tech theme!) and keeps pre_revert snapshot
    let reverted = expect_json_ok(
        call_port(
            &port,
            "revert_slides",
            json!({"path": "slides/deck.pptx", "version": 1}),
        ),
        "revert_slides v1",
    );
    assert_eq!(reverted["ok"], true);
    assert_eq!(reverted["restored_version"], 1);
    assert_eq!(reverted["theme_preset"], "midnight_tech");
    assert_eq!(reverted["pptx_qa"]["ok"], true);
    assert!(reverted["versions"].as_array().unwrap().len() >= 4);

    // Non-existent snapshot version rejected cleanly
    let bad_ver = expect_error_text(
        call_port(
            &port,
            "revert_slides",
            json!({"path": "slides/deck.pptx", "version": 99}),
        ),
        "revert_slides missing version",
    );
    assert!(bad_ver.contains("not found"), "{bad_ver}");

    // 7. edit_video & revert_video validate owner, manifest, scenes, and subtitle overrides via tofu_media_studio::motion
    let job_dir = ws.join(".tofu/motion_video/vid-job-1");
    fs::create_dir_all(job_dir.join("scenes/scene-001/.versions")).unwrap();
    fs::write(
        job_dir.join("job.json"),
        json!({
            "user_id": OWNER_ID,
            "state": "done",
            "narration": true,
            "burn_in": true,
            "width": 1080,
            "height": 1920,
            "model": "test-author"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(job_dir.join("final.mp4"), b"stub-final").unwrap();
    fs::write(job_dir.join("final_silent.mp4"), b"stub-silent").unwrap();
    fs::write(
        job_dir.join("final.srt"),
        "1\n00:00:00,000 --> 00:00:04,000\nHello world.\n",
    )
    .unwrap();
    fs::write(
        job_dir.join("scenes.json"),
        json!([{"id": "scene-001", "start": 0.0, "end": 4.0, "text": "Hello world."}]).to_string(),
    )
    .unwrap();
    fs::write(
        job_dir.join("scenes/scene-001/index.html"),
        "<html><body><h1>Scene 1</h1></body></html>",
    )
    .unwrap();
    fs::write(
        job_dir.join("scenes/scene-001/.versions/versions.json"),
        json!([]).to_string(),
    )
    .unwrap();

    // edit_video(rewrite) admits owned scene & reports missing authored html honestly
    let rewrite_err = expect_error_text(
        call_port(
            &port,
            "edit_video",
            json!({"task_id": "vid-job-1", "scene": "1", "instruction": "make title bigger", "op": "rewrite"}),
        ),
        "edit_video rewrite admitted",
    );
    assert!(
        rewrite_err.contains("admitted scene 'scene-001'"),
        "expected scene admission, got: {rewrite_err}"
    );

    // edit_video(set_subtitle_style) validates overrides via subtitle_revision::admit_subtitle_revision
    let bad_sub = expect_error_text(
        call_port(
            &port,
            "edit_video",
            json!({"task_id": "vid-job-1", "op": "set_subtitle_style", "style": {"font_scale": 99.0}}),
        ),
        "edit_video invalid subtitle scale",
    );
    assert!(
        bad_sub.contains("font_scale")
            || bad_sub.contains("subtitle")
            || bad_sub.contains("invalid"),
        "expected subtitle validation error, got: {bad_sub}"
    );

    // revert_video rejects missing snapshot version via scene_revision::admit_scene_revision
    let rev_missing = expect_error_text(
        call_port(
            &port,
            "revert_video",
            json!({"task_id": "vid-job-1", "scene": "1", "version": 5}),
        ),
        "revert_video missing snapshot",
    );
    assert!(
        rev_missing.contains("snapshot does not exist"),
        "expected missing snapshot error, got: {rev_missing}"
    );

    // Foreign owner refused fail-closed on edit_video!
    let foreign_port = ProductionToolPort::new(ws.clone(), 999, "foreign", None, None)
        .with_domain_cli(Arc::clone(&pool));
    let foreign_err = expect_error_text(
        call_port(
            &foreign_port,
            "edit_video",
            json!({"task_id": "vid-job-1", "scene": "1", "instruction": "hijack", "op": "rewrite"}),
        ),
        "edit_video foreign owner",
    );
    assert!(
        foreign_err.contains("not found")
            || foreign_err.contains("owner")
            || foreign_err.contains("permission")
            || foreign_err.contains("denied"),
        "expected owner refusal, got: {foreign_err}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn title_only_paper_audit_uses_the_returned_openalex_works() {
    let ws = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(ws.path().into(), OWNER_ID, "audit", None, None)
        .with_domain_cli(DomainCliPool::new());
    fs::write(
        ws.path().join("main.tex"),
        r"\documentclass{article}\begin{document}\cite{example}\bibliography{refs}\end{document}",
    )
    .unwrap();
    fs::write(
        ws.path().join("refs.bib"),
        "@article{example,\n title={Shared Evidence},\n year={2024}\n}\n",
    )
    .unwrap();
    let response = json!({"results": [
        {"id": "https://openalex.org/W1", "display_name": "Other Work"},
        {"id": "https://openalex.org/W2", "display_name": "Shared Evidence", "publication_year": 2024}
    ]});
    let (base, server) = spawn_one_shot_http_server(vec![(
        200,
        "application/json",
        serde_json::to_vec(&response).unwrap(),
    )]);
    let audit = expect_json_ok(
        call_port(
            &port,
            "paper_citation_audit",
            json!({"path": "main.tex", "openalex_base": base}),
        ),
        "paper_citation_audit",
    );
    assert_eq!(audit["rows"][0]["status"], "verified", "{audit}");
    assert_eq!(audit["rows"][0]["evidence"]["openalex_id"], "W2");
    assert!(server.join().unwrap()[0].contains("/works?search="));

    let local = expect_json_ok(
        call_port(&port, "paper_citation_audit", json!({"path": "main.tex"})),
        "local paper_citation_audit",
    );
    assert_eq!(local["rows"][0]["key"], "example");
    assert_eq!(local["rows"][0]["status"], "skipped");
    assert_eq!(local["rows"][0]["reason"], "local_audit_only");
}

#[test]
fn paper_tools_full_suite_executes_real_tofu_paper_logic_and_confinement() {
    let ws = unique_dir("paper-suite");
    let pool = DomainCliPool::new();
    let port = ProductionToolPort::new(ws.clone(), OWNER_ID, "paper-task", None, None)
        .with_domain_cli(Arc::clone(&pool));

    // 1. paper_scaffold generates skeleton without writing files
    let scaff = expect_json_ok(
        call_port(
            &port,
            "paper_scaffold",
            json!({"title": "Deterministic Rust Agents", "sections": ["Introduction", "Method", "Conclusion"], "path": "draft"}),
        ),
        "paper_scaffold",
    );
    assert_eq!(scaff["ok"], true);
    assert_eq!(scaff["written"], false);
    assert!(
        !ws.join("draft").exists(),
        "paper_scaffold must not write to disk"
    );

    // 2. paper_write writes project-confined sources & validates
    let tex_src = r#"\documentclass{article}
\usepackage{graphicx}
\begin{document}
\title{Deterministic Rust Agents}
\begin{abstract}
We present a verified pure-Rust agent stack.
\end{abstract}
\section{Introduction}
Transformers changed sequence modeling dramatically.
We also cite a missing reference \cite{missing_ref_2026}.
\begin{figure}
\includegraphics{figs/nonexistent_plot.png}
\caption{Latency plot.}
\end{figure}
\section{Conclusion}
Everything is reproducible.
\bibliography{refs}
\end{document}
"#;
    let written = expect_json_ok(
        call_port(
            &port,
            "paper_write",
            json!({"out_path": "paper/main.tex", "content": tex_src}),
        ),
        "paper_write",
    );
    assert_eq!(written["ok"], true);
    assert!(ws.join("paper/main.tex").is_file());

    // Path confinement refusal on paper_write
    let esc = expect_error_text(
        call_port(
            &port,
            "paper_write",
            json!({"out_path": "../escape.tex", "content": "bad"}),
        ),
        "paper_write escape",
    );
    assert!(esc.contains("confinement"), "{esc}");

    // 3. paper_read reads .tex, .bib, AND real .pdf from disk!
    fs::write(
        ws.join("paper/refs.bib"),
        "@article{unused2024,\n  title={Unused Reference},\n  author={Doe, Jane},\n  year={2024}\n}\n",
    )
    .unwrap();
    fs::write(
        ws.join("paper/sample.pdf"),
        build_minimal_pdf("Verified PDF Text Extraction"),
    )
    .unwrap();

    let read_tex = expect_json_ok(
        call_port(&port, "paper_read", json!({"path": "paper/main.tex"})),
        "paper_read tex",
    );
    assert_eq!(read_tex["kind"], "tex");
    assert_eq!(read_tex["sections"].as_array().unwrap().len(), 2);

    let read_bib = expect_json_ok(
        call_port(&port, "paper_read", json!({"path": "paper/refs.bib"})),
        "paper_read bib",
    );
    assert_eq!(read_bib["kind"], "bib");
    assert_eq!(read_bib["count"], 1);

    let read_pdf = expect_json_ok(
        call_port(&port, "paper_read", json!({"path": "paper/sample.pdf"})),
        "paper_read pdf",
    );
    assert_eq!(read_pdf["kind"], "pdf");
    assert_eq!(read_pdf["page_count"], 1);
    assert!(
        read_pdf["text"]
            .as_str()
            .unwrap()
            .contains("Verified PDF Text Extraction"),
        "pdf text: {}",
        read_pdf["text"]
    );

    // 4. paper_check detects missing graphics & undefined citations on source scope
    let checked = expect_json_ok(
        call_port(
            &port,
            "paper_check",
            json!({"path": "paper/main.tex", "scope": "source"}),
        ),
        "paper_check",
    );
    assert_eq!(checked["ok"], false);
    assert!(checked["error_count"].as_u64().unwrap() >= 1);
    let codes: Vec<&str> = checked["source_rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["code"].as_str())
        .collect();
    assert!(
        codes.contains(&"includegraphics_missing_file") || codes.contains(&"undefined_citation"),
        "expected real source check findings, got: {codes:?}"
    );

    // 5. paper_citation_audit AND paper_cite_audit alias detect undefined & unused entries!
    for tool_name in ["paper_citation_audit", "paper_cite_audit"] {
        let audit = expect_json_ok(
            call_port(&port, tool_name, json!({"path": "paper/main.tex"})),
            tool_name,
        );
        assert_eq!(audit["ok"], false);
        assert_eq!(audit["undefined"], json!(["missing_ref_2026"]));
        assert_eq!(audit["unused"], json!(["unused2024"]));
        assert_eq!(audit["entries_total"], 1);
    }

    // 6. paper_cite_search queries mock OpenAlex server and reranks candidates by title
    let mock_openalex = json!({
        "results": [
            {
                "id": "https://openalex.org/W111",
                "display_name": "Unrelated Cooking Paper",
                "title": "Unrelated Cooking Paper",
                "publication_year": 2020,
                "doi": "https://doi.org/10.1000/cook",
                "authorships": [{"author": {"display_name": "Chef One"}}],
                "cited_by_count": 10
            },
            {
                "id": "https://openalex.org/W2741809807",
                "display_name": "Attention Is All You Need",
                "title": "Attention Is All You Need",
                "publication_year": 2017,
                "doi": "https://doi.org/10.48550/arXiv.1706.03762",
                "authorships": [{"author": {"display_name": "Ashish Vaswani"}}],
                "cited_by_count": 120000
            }
        ]
    });
    let (api_base, srv) = spawn_one_shot_http_server(vec![(
        200,
        "application/json",
        serde_json::to_vec(&mock_openalex).unwrap(),
    )]);
    let search_res = expect_json_ok(
        call_port(
            &port,
            "paper_cite_search",
            json!({"query": "Attention Is All You Need", "limit": 5, "openalex_base": api_base}),
        ),
        "paper_cite_search",
    );
    assert_eq!(search_res["ok"], true);
    assert_eq!(search_res["count"], 2);
    assert_eq!(
        search_res["candidates"][0]["title"],
        "Attention Is All You Need"
    );
    let reqs = srv.join().unwrap();
    assert!(reqs[0].contains("/works?search="));

    // 7. paper_cite_insert appends deduplicated BibTeX and inserts \cite{key} at unique anchor
    let inserted = expect_json_ok(
        call_port(
            &port,
            "paper_cite_insert",
            json!({
                "path": "paper/main.tex",
                "cite_file": "paper/refs.bib",
                "tex_file": "paper/main.tex",
                "work": mock_openalex["results"][1],
                "key": "vaswani2017attention",
                "anchor": "sequence modeling dramatically",
                "anchor_position": "after"
            }),
        ),
        "paper_cite_insert",
    );
    assert_eq!(inserted["ok"], true);
    assert_eq!(inserted["key"], "vaswani2017attention");
    assert_eq!(inserted["added"], json!(["vaswani2017attention"]));
    assert_eq!(inserted["inserted"], true);
    assert!(fs::read_to_string(ws.join("paper/refs.bib"))
        .unwrap()
        .contains("@article{vaswani2017attention,"));
    assert!(fs::read_to_string(ws.join("paper/main.tex"))
        .unwrap()
        .contains("sequence modeling dramatically\\cite{vaswani2017attention}"));

    // Calling again deduplicates both .bib entry and .tex citation!
    let dedup = expect_json_ok(
        call_port(
            &port,
            "paper_cite_insert",
            json!({
                "path": "paper/main.tex",
                "cite_file": "paper/refs.bib",
                "tex_file": "paper/main.tex",
                "work": mock_openalex["results"][1],
                "key": "vaswani2017attention",
                "anchor": "sequence modeling dramatically"
            }),
        ),
        "paper_cite_insert dedup",
    );
    assert_eq!(dedup["skipped"], json!(["vaswani2017attention"]));
    assert_eq!(dedup["already_cited"], true);
    assert_eq!(dedup["inserted"], false);

    // DOI deduplication must never leave an undefined cite key in the source.
    let original_bib = fs::read_to_string(ws.join("paper/refs.bib")).unwrap();
    let original_tex = fs::read_to_string(ws.join("paper/main.tex")).unwrap();
    let refusal = expect_error_text(
        call_port(
            &port,
            "paper_cite_insert",
            json!({
                "path": "paper/main.tex",
                "cite_file": "paper/refs.bib",
                "tex_file": "paper/main.tex",
                "work": mock_openalex["results"][1],
                "key": "undefined_alias",
                "anchor": "Everything is reproducible."
            }),
        ),
        "duplicate DOI under a different key",
    );
    assert!(refusal.contains("undefined_alias"), "{refusal}");
    assert_eq!(
        fs::read_to_string(ws.join("paper/refs.bib")).unwrap(),
        original_bib
    );
    assert_eq!(
        fs::read_to_string(ws.join("paper/main.tex")).unwrap(),
        original_tex
    );

    // 8. paper_propose_edits validates hunks without mutating files on disk!
    let before_main = fs::read_to_string(ws.join("paper/main.tex")).unwrap();
    let proposed = expect_json_ok(
        call_port(
            &port,
            "paper_propose_edits",
            json!({
                "path": "paper/main.tex",
                "edits": [
                    {
                        "path": "main.tex",
                        "search": "Everything is reproducible.",
                        "replace": "All experiments are deterministically reproducible.",
                        "description": "Strengthen conclusion wording"
                    },
                    {
                        "path": "main.tex",
                        "search": "TEXT_THAT_DOES_NOT_EXIST_IN_FILE",
                        "replace": "nope",
                        "description": "Invalid anchor"
                    }
                ]
            }),
        ),
        "paper_propose_edits",
    );
    assert_eq!(proposed["applied"], false);
    assert_eq!(proposed["valid_count"], 1);
    assert_eq!(proposed["failed_count"], 1);
    assert_eq!(proposed["edits"][0]["status"], "pending");
    assert_eq!(proposed["edits"][1]["status"], "failed");
    assert_eq!(
        fs::read_to_string(ws.join("paper/main.tex")).unwrap(),
        before_main,
        "paper_propose_edits must never mutate files on disk"
    );

    // 9. paper_layout works both without SyncTeX (outline + PDF pages) and with SyncTeX
    fs::write(
        ws.join("paper/main.pdf"),
        build_minimal_pdf("Compiled Layout PDF"),
    )
    .unwrap();
    let layout_no_sync = expect_json_ok(
        call_port(&port, "paper_layout", json!({"path": "paper/main.tex"})),
        "paper_layout without synctex",
    );
    assert_eq!(layout_no_sync["ok"], true);
    assert_eq!(layout_no_sync["has_synctex"], false);
    assert_eq!(layout_no_sync["pages"], 1);
    assert_eq!(layout_no_sync["sections"].as_array().unwrap().len(), 2);

    // 10. paper_import_arxiv extracts real .tar.gz atomically, discovers main.tex, refuses overwrite & traversal!
    let good_tar_gz = build_tar_gz(&[
        (
            "root_paper.tex",
            b"\\documentclass{article}\n\\begin{document}\nHello arXiv\n\\end{document}\n",
        ),
        ("refs.bib", b"@misc{a, title={A}}\n"),
    ]);
    let (arxiv_base, arxiv_srv) =
        spawn_one_shot_http_server(vec![(200, "application/gzip", good_tar_gz)]);
    let imported = expect_json_ok(
        call_port(
            &port,
            "paper_import_arxiv",
            json!({"arxiv": "2301.12345", "eprint_url": format!("{arxiv_base}/e-print/2301.12345")}),
        ),
        "paper_import_arxiv",
    );
    assert_eq!(imported["ok"], true);
    assert_eq!(imported["arxiv_id"], "2301.12345");
    assert_eq!(imported["main_file"], "root_paper.tex");
    assert_eq!(imported["file_count"], 2);
    assert!(ws.join("arxiv-2301.12345/root_paper.tex").is_file());
    let _ = arxiv_srv.join().unwrap();

    // Refuses overwriting existing arxiv dir
    let dup_import = expect_error_text(
        call_port(
            &port,
            "paper_import_arxiv",
            json!({"arxiv": "2301.12345", "eprint_url": "http://127.0.0.1:1/unused"}),
        ),
        "paper_import_arxiv no overwrite",
    );
    assert!(dup_import.contains("already exists"), "{dup_import}");

    // Refuses tar-slip traversal archive!
    let evil_tar = build_tar_gz(&[("../evil.tex", b"pwned")]);
    fs::write(ws.join("evil.tar.gz"), evil_tar).unwrap();
    let evil_err = expect_error_text(
        call_port(
            &port,
            "paper_import_arxiv",
            json!({"arxiv": "2301.99999", "archive_path": "evil.tar.gz"}),
        ),
        "paper_import_arxiv traversal",
    );
    assert!(
        evil_err.contains("archive_unsafe")
            || evil_err.contains("..")
            || evil_err.contains("escape"),
        "{evil_err}"
    );
    assert!(!ws.join("evil.tex").exists());

    // 11. paper_review builds real peer-review dossier from project .tex/.bib
    let dossier = expect_json_ok(
        call_port(
            &port,
            "paper_review",
            json!({"path": "paper/main.tex", "focus": "reproducibility"}),
        ),
        "paper_review dossier",
    );
    assert_eq!(dossier["ok"], true);
    assert!(dossier["dossier"]
        .as_str()
        .unwrap()
        .contains("Peer-review dossier"));
    assert!(dossier["dossier"]
        .as_str()
        .unwrap()
        .contains("reproducibility"));

    // 12. paper_build refuses cleanly when storage/Overleaf binding missing
    let pb_err = expect_error_text(
        call_port(&port, "paper_build", json!({"action": "compile"})),
        "paper_build without storage",
    );
    assert!(pb_err.contains("storage authority"), "{pb_err}");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn browser_tools_wire_close_tab_alias_access_grants_redaction_site_and_download() {
    let dir = unique_dir("browser-suite");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();

    // Configure read denial on denied.example and write grant on allowed.example!
    fs::write(
        ws.join("browser_access.json"),
        json!({
            "users": {
                "7": {
                    "read_denied_domains": ["denied.example"],
                    "write_grants": [{
                        "domain": "allowed.example",
                        "client_id": "laptop",
                        "profile": "work",
                        "expires_at": 4_102_444_800.0
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let bridge = BrowserBridge::new(ws.clone());
    let extension = {
        let bridge = Arc::clone(&bridge);
        thread::spawn(move || {
            let mut poll = json!({
                "clientId": "laptop",
                "profile": "work",
                "protocolVersion": 2,
                "capabilities": [
                    "tabs",
                    "read",
                    "click",
                    "execute",
                    "devtools_console",
                    "network_capture",
                    "network_body",
                    "js_debugger",
                    "cookie_match",
                    "frame_authority",
                    "downloads"
                ],
                "results": []
            });
            loop {
                let Ok(resp) = bridge.poll(OWNER_ID, &poll) else {
                    break;
                };
                let cmds = resp["commands"].as_array().cloned().unwrap_or_default();
                if cmds.is_empty() {
                    poll["results"] = json!([]);
                    continue;
                }
                let mut results = Vec::new();
                for cmd in cmds {
                    let cid = cmd["id"].clone();
                    let kind = cmd["type"].as_str().unwrap_or("");
                    let params = &cmd["params"];
                    let res = match kind {
                        "list_tabs" => json!([
                            {"id": 11, "url": "https://allowed.example/app", "automation": true, "isClient": false},
                            {"id": 12, "url": "https://allowed.example/other", "automation": true, "isClient": false},
                            {"id": 99, "url": "https://allowed.example/user-tab", "automation": false, "isClient": false}
                        ]),
                        "close_tab" => json!({"closed": true, "tabId": params["tabId"]}),
                        "page_state" => json!({
                            "url": "https://allowed.example/app",
                            "frame": {"frameId": 0, "url": "https://allowed.example/app", "documentId": "doc-1"}
                        }),
                        "page_check" => json!({
                            "checked": params["checked"],
                            "scrollTo": params["scrollTo"],
                            "selector": params["selector"]
                        }),
                        "devtools" => json!({
                            "action": params["action"],
                            "entries": [{"level": "log", "text": "hello console"}]
                        }),
                        "get_cookies" => json!([
                            {"name": "session_id", "value": "SUPER_SECRET_COOKIE_123", "domain": "allowed.example", "path": "/", "httpOnly": true, "secure": true}
                        ]),
                        "get_history" => json!([
                            {"url": "https://allowed.example/docs?token=secret-tok", "title": "Allowed Docs", "visitCount": 3},
                            {"url": "https://denied.example/private", "title": "Secret Page", "visitCount": 9}
                        ]),
                        "research_url" => json!({
                            "url": params["url"],
                            "title": "Deep Research Page",
                            "text": "Structured research body",
                            "pagesVisited": 2,
                            "coverage": {"visited": 2}
                        }),
                        "site_capability" => json!({
                            "ok": true,
                            "site": params["site"],
                            "operation": params["operation"],
                            "items": [{"id": "PR-42", "title": "Wire tools"}]
                        }),
                        "download_url" => json!({
                            "dataBase64": base64::engine::general_purpose::STANDARD.encode(b"authenticated-browser-bytes")
                        }),
                        _ => json!({"ok": true}),
                    };
                    results.push(json!({"id": cid, "result": res, "error": null}));
                }
                poll["results"] = Value::Array(results);
            }
        })
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    while bridge.select_device(OWNER_ID, Some("laptop")).is_err() {
        assert!(Instant::now() < deadline, "extension did not register");
        thread::yield_now();
    }

    let browser_tools = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
    let mut port = ProductionToolPort::new(ws.clone(), OWNER_ID, "br-task", None, None)
        .with_storage(Arc::clone(&client), "conv-br-1");
    port.browser = Some(browser_tools);

    // 1. browser_close_tab closes multiple automation tabs & refuses closing user tab 99
    let closed_multi = expect_json_ok(
        call_port(&port, "browser_close_tab", json!({"tab_ids": [11, 12]})),
        "browser_close_tab multi",
    );
    assert_eq!(closed_multi["ok"], true);
    assert_eq!(closed_multi["closed"].as_array().unwrap().len(), 2);

    let refuse_user_tab = expect_error_text(
        call_port(&port, "browser_close_tab", json!({"tab_id": 99})),
        "browser_close_tab non-automation",
    );
    assert!(
        refuse_user_tab.contains("Only automation tabs"),
        "{refuse_user_tab}"
    );

    // 2. browser_check sends page_check with write grant and normalizes snake_case -> camelCase
    let chk = expect_json_ok(
        call_port(
            &port,
            "browser_check",
            json!({"tab_id": 11, "selector": "#agree", "checked": true, "scroll_to": false}),
        ),
        "browser_check",
    );
    assert_eq!(chk["checked"], true);
    assert_eq!(chk["scrollTo"], false);
    assert_eq!(chk["selector"], "#agree");

    // 3. browser_devtools: console_read & evaluate succeed on granted domain; denied source_url refused!
    let dt_read = expect_json_ok(
        call_port(
            &port,
            "browser_devtools",
            json!({"tab_id": 11, "action": "console_read"}),
        ),
        "browser_devtools console_read",
    );
    assert_eq!(dt_read["action"], "console_read");
    let dt_denied = expect_error_text(
        call_port(
            &port,
            "browser_devtools",
            json!({"tab_id": 11, "action": "breakpoint_set", "source_url": "https://denied.example/app.js", "line_number": 5}),
        ),
        "browser_devtools denied source_url",
    );
    assert!(dt_denied.contains("read access denied"), "{dt_denied}");

    // 4. browser_get_cookies ALWAYS strips raw cookie values & refuses denied domain!
    let cookies = expect_json_ok(
        call_port(
            &port,
            "browser_get_cookies",
            json!({"url": "https://allowed.example/app"}),
        ),
        "browser_get_cookies",
    );
    assert_eq!(cookies["values_redacted"], true);
    assert_eq!(cookies["cookies"][0]["name"], "session_id");
    assert!(
        cookies["cookies"][0].get("value").is_none(),
        "raw cookie value must NEVER be exposed: {cookies}"
    );
    assert!(!cookies.to_string().contains("SUPER_SECRET_COOKIE_123"));

    let cookie_denied = expect_error_text(
        call_port(
            &port,
            "browser_get_cookies",
            json!({"domain": "denied.example"}),
        ),
        "browser_get_cookies denied",
    );
    assert!(cookie_denied.contains("denied"), "{cookie_denied}");

    // 5. browser_get_history filters out read-denied domains and redacts query tokens
    let hist = expect_json_ok(
        call_port(&port, "browser_get_history", json!({"query": "docs"})),
        "browser_get_history",
    );
    assert_eq!(hist["count"], 1);
    let hist_url = hist["items"][0]["url"].as_str().unwrap();
    assert!(hist_url.contains("allowed.example"));
    assert!(!hist_url.contains("secret-tok"), "token leaked: {hist_url}");

    // 6. browser_research_page runs against allowed URL and refuses denied URL
    let res_page = expect_json_ok(
        call_port(
            &port,
            "browser_research_page",
            json!({"url": "https://allowed.example/report", "mode": "both", "max_pages": 2}),
        ),
        "browser_research_page",
    );
    assert_eq!(res_page["title"], "Deep Research Page");

    let res_denied = expect_error_text(
        call_port(
            &port,
            "browser_research_page",
            json!({"url": "https://denied.example/secret"}),
        ),
        "browser_research_page denied",
    );
    assert!(res_denied.contains("denied"), "{res_denied}");

    // 7. browser_site: discover -> inspect (with storage) -> execute -> out-of-scope refusal!
    let site_disc = expect_json_ok(
        call_port(&port, "browser_site", json!({})),
        "browser_site discover",
    );
    assert_eq!(site_disc["mode"], "discover");
    assert!(site_disc["sites"].as_array().unwrap().len() >= 5);

    let site_insp = expect_json_ok(
        call_port(&port, "browser_site", json!({"site": "github"})),
        "browser_site inspect",
    );
    assert_eq!(site_insp["mode"], "inspect");
    assert_eq!(site_insp["site"]["site"], "github");

    let site_exec = expect_json_ok(
        call_port(
            &port,
            "browser_site",
            json!({"site": "github", "operation": "read_pr", "params": {"url": "https://github.com/org/repo/pull/42"}}),
        ),
        "browser_site execute",
    );
    assert_eq!(site_exec["site"], "github");
    assert_eq!(site_exec["operation"], "read_pr");

    let site_oob = expect_error_text(
        call_port(
            &port,
            "browser_site",
            json!({"site": "github", "operation": "read_pr", "params": {"url": "https://evil.example/phish"}}),
        ),
        "browser_site out of scope",
    );
    assert!(site_oob.contains("outside adapter domains"), "{site_oob}");

    // 8. browser_preview_page validates mutually exclusive path/url and confinement without needing extension
    let prev_both = expect_error_text(
        call_port(
            &port,
            "browser_preview_page",
            json!({"path": "a.html", "url": "https://allowed.example"}),
        ),
        "preview both path and url",
    );
    assert!(prev_both.contains("exactly one"), "{prev_both}");

    let prev_non_html = expect_error_text(
        call_port(&port, "browser_preview_page", json!({"path": "notes.txt"})),
        "preview non-html",
    );
    assert!(prev_non_html.contains(".html"), "{prev_non_html}");

    // 9. browser_download_url_to_server: server_http success AND browser_extension fallback on HTTP 403!
    let payload_bytes = b"hello-tofu-staged-artifact-bytes".to_vec();
    let expected_sha = hex::encode(Sha256::digest(&payload_bytes));
    let (dl_base, dl_srv) = spawn_one_shot_http_server(vec![
        (200, "application/octet-stream", payload_bytes.clone()),
        (403, "text/plain", b"login required".to_vec()),
    ]);
    port.web_config.allow_private_ips = true;

    let dl_http = expect_json_ok(
        call_port(
            &port,
            "browser_download_url_to_server",
            json!({"url": format!("{dl_base}/release.tar.gz")}),
        ),
        "browser_download_url_to_server server_http",
    );
    assert_eq!(dl_http["ok"], true);
    assert_eq!(dl_http["location"], "server_staging");
    assert_eq!(dl_http["transport"], "server_http");
    assert_eq!(dl_http["bytes"], payload_bytes.len());
    assert_eq!(dl_http["sha256"], expected_sha);
    assert_eq!(
        fs::read(dl_http["path"].as_str().unwrap()).unwrap(),
        payload_bytes
    );

    // Second request gets HTTP 403 -> automatically falls back to connected browser extension!
    let dl_fallback = expect_json_ok(
        call_port(
            &port,
            "browser_download_url_to_server",
            json!({"url": format!("{dl_base}/private.bin")}),
        ),
        "browser_download_url_to_server browser_extension fallback",
    );
    assert_eq!(dl_fallback["ok"], true);
    assert_eq!(dl_fallback["transport"], "browser_extension");
    assert_eq!(
        fs::read(dl_fallback["path"].as_str().unwrap()).unwrap(),
        b"authenticated-browser-bytes"
    );
    let _ = dl_srv.join().unwrap();

    // Disconnected bridge refuses clearly!
    let disconnected = ProductionToolPort::new(ws.clone(), OWNER_ID, "br-off", None, None);
    let off_err = expect_error_text(
        call_port(
            &disconnected,
            "browser_site",
            json!({"site": "github", "operation": "read_pr"}),
        ),
        "browser_site disconnected",
    );
    assert!(off_err.contains("browser_disconnected"), "{off_err}");

    bridge.close();
    extension.join().unwrap();
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn produce_report_integration_submit_search_settings_and_upgraded_domain_cli_ops_work() {
    let dir = unique_dir("report-settings-domain");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let pool = DomainCliPool::new();
    let settings_file = dir.join("settings.json");

    let mut port = ProductionToolPort::new(ws.clone(), OWNER_ID, "ops-task", None, None)
        .with_storage(Arc::clone(&client), "conv-ops-1")
        .with_domain_cli(Arc::clone(&pool));
    port.web_config.fetch_quality_settings = Some(settings_file.clone());

    // 1. produce_report: Schema A ({topic, depth, lang, sources, out_path})
    let report = expect_json_ok(
        call_port(
            &port,
            "produce_report",
            json!({
                "topic": "Rust Agent Runtime Benchmarks",
                "depth": "standard",
                "lang": "en",
                "sources": ["https://example.org/bench-2026"],
                "out_path": "reports/benchmarks.md"
            }),
        ),
        "produce_report topic schema",
    );
    assert_eq!(report["ok"], true);
    assert_eq!(report["mode"], "report");
    assert_eq!(report["section_count"], 5);
    assert!(report["word_count"].as_u64().unwrap() > 20);
    assert_eq!(report["source_count"], 1);
    let report_disk = fs::read_to_string(ws.join("reports/benchmarks.md")).unwrap();
    assert!(report_disk.contains("# Rust Agent Runtime Benchmarks"));
    assert_eq!(
        report["sha256"].as_str().unwrap(),
        hex::encode(Sha256::digest(report_disk.as_bytes()))
    );

    // produce_report: Schema B ({protocol, runs, claims, history}) still works seamlessly!
    let audit_report = expect_json_ok(
        call_port(
            &port,
            "produce_report",
            json!({"protocol": {}, "runs": [], "claims": []}),
        ),
        "produce_report protocol schema",
    );
    assert_eq!(audit_report["ok"], true);
    assert_eq!(audit_report["mode"], "research_audit");
    assert!(audit_report.get("decision").is_some());
    assert!(audit_report.get("manuscript_audit").is_some());

    // 2. update_search_settings: pure read -> valid block -> invalid block rejected -> unblock
    let ss_read = expect_json_ok(
        call_port(&port, "update_search_settings", json!({})),
        "update_search_settings read",
    );
    assert_eq!(ss_read["action"], "read");
    assert_eq!(ss_read["fetch_skip_domains"], json!([]));

    let ss_block = expect_json_ok(
        call_port(
            &port,
            "update_search_settings",
            json!({"block_domain": "spam.example:8443/ads"}),
        ),
        "update_search_settings block",
    );
    assert_eq!(ss_block["ok"], true);
    assert_eq!(ss_block["changed"], true);
    assert_eq!(
        ss_block["fetch_skip_domains"],
        json!(["spam.example:8443/ads"])
    );
    // Verify hot-reloaded settings file on disk!
    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
    assert_eq!(
        on_disk["search"]["fetch_skip_domains"],
        json!(["spam.example:8443/ads"])
    );

    // Invalid blocklist entry rejected via tofu_search_native::safety::valid_blocklist_entry
    let ss_bad = expect_error_text(
        call_port(
            &port,
            "update_search_settings",
            json!({"block_domain": "http://not a valid host"}),
        ),
        "update_search_settings invalid entry",
    );
    assert!(ss_bad.contains("rejected"), "{ss_bad}");

    // Unblock removes rule cleanly
    let ss_unblock = expect_json_ok(
        call_port(
            &port,
            "update_search_settings",
            json!({"unblock_domain": "spam.example:8443/ads"}),
        ),
        "update_search_settings unblock",
    );
    assert_eq!(ss_unblock["ok"], true);
    assert_eq!(ss_unblock["fetch_skip_domains"], json!([]));

    // 3. knowledge_upsert persists into TofuDB and becomes immediately searchable!
    let upserted = expect_json_ok(
        call_port(
            &port,
            "knowledge_upsert",
            json!({
                "name": "Architecture Notes.md",
                "content": "# TofuDB Search\n\nGram-posting hybrid BM25 retrieval executes natively in Rust with zero Python bridges."
            }),
        ),
        "knowledge_upsert",
    );
    assert_eq!(upserted["ok"], true);
    assert_eq!(upserted["persisted"], true);
    assert!(upserted["chunk_count"].as_u64().unwrap() >= 1);
    assert!(upserted["sha256"].as_str().unwrap().len() == 64);

    let listed = expect_json_ok(
        call_port(&port, "knowledge_list", json!({})),
        "knowledge_list after upsert",
    );
    assert!(
        listed.to_string().contains("Architecture Notes.md"),
        "expected upserted doc in knowledge_list: {listed}"
    );

    let empty_kb_err = expect_error_text(
        call_port(&port, "knowledge_upsert", json!({"content": "   "})),
        "knowledge_upsert empty",
    );
    assert!(
        empty_kb_err.contains("KnowledgeStudioError"),
        "{empty_kb_err}"
    );

    // 4. skills_manage validates SKILL.md frontmatter, seals package, and installs atomically
    let src_skill = ws.join("src_skill");
    fs::create_dir_all(&src_skill).unwrap();
    fs::write(
        src_skill.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Deterministic test skill\n---\n\n# Demo Skill\n",
    )
    .unwrap();
    fs::write(src_skill.join("helper.txt"), "helper payload").unwrap();

    let installed = expect_json_ok(
        call_port(
            &port,
            "skills_manage",
            json!({"skill_root": "src_skill", "dest_dir": "installed/demo-skill"}),
        ),
        "skills_manage install",
    );
    assert_eq!(installed["ok"], true);
    assert_eq!(installed["action"], "install");
    assert_eq!(installed["meta"]["name"], "demo-skill");
    assert_eq!(installed["file_count"], 2);
    assert_eq!(installed["copied_files"], 2);
    assert!(ws.join("installed/demo-skill/SKILL.md").is_file());

    // Invalid skill missing required description frontmatter fails closed
    let bad_skill = ws.join("bad_skill");
    fs::create_dir_all(&bad_skill).unwrap();
    fs::write(bad_skill.join("SKILL.md"), "---\nname: broken\n---\n").unwrap();
    let bad_skill_err = expect_error_text(
        call_port(&port, "skills_manage", json!({"skill_root": "bad_skill"})),
        "skills_manage invalid frontmatter",
    );
    assert!(bad_skill_err.contains("description"), "{bad_skill_err}");

    // 5. orchestration_plan & orchestration_run validate graph & fail with typed error on invalid graphs
    let valid_flow = json!({
        "name": "Research Pipeline",
        "nodes": [
            {"id": "n_start", "type": "control", "kind": "start"},
            {"id": "n_worker", "type": "role", "role": "general"},
            {"id": "n_stop", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "n_start", "to": "n_worker"},
            {"from": "n_worker", "to": "n_stop"}
        ]
    });
    let o_plan = expect_json_ok(
        call_port(
            &port,
            "orchestration_plan",
            json!({"definition": valid_flow}),
        ),
        "orchestration_plan valid",
    );
    assert_eq!(o_plan["ok"], true);
    assert_eq!(o_plan["mode"], "plan");
    assert!(o_plan["plan"].is_object());

    let o_run = expect_json_ok(
        call_port(
            &port,
            "orchestration_run",
            json!({"definition": valid_flow}),
        ),
        "orchestration_run valid",
    );
    assert_eq!(o_run["ok"], true);
    assert_eq!(o_run["mode"], "run_prepared");
    assert!(o_run["adapter_state"].is_object());

    let invalid_orch = expect_error_text(
        call_port(
            &port,
            "orchestration_plan",
            json!({"nodes": [], "edges": []}),
        ),
        "orchestration_plan invalid",
    );
    assert!(
        invalid_orch.contains("OrchestrationValidationError"),
        "{invalid_orch}"
    );

    // 6. translate_text & translate_document refuse with clear UnsupportedOperation
    for tname in ["translate_text", "translate_document"] {
        let terr = expect_error_text(
            call_port(&port, tname, json!({"text": "Hello", "target_lang": "zh"})),
            tname,
        );
        assert!(terr.contains("UnsupportedOperation"), "{terr}");
    }

    // 7. integration_submit submits a real verified worktree commit into LandingQueue!
    let main_repo = dir.join("main_repo");
    let writer_wt = dir.join("writer_wt");
    fs::create_dir_all(&main_repo).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "ToFu Test")
            .env("GIT_AUTHOR_EMAIL", "test@tofu.local")
            .env("GIT_COMMITTER_NAME", "ToFu Test")
            .env("GIT_COMMITTER_EMAIL", "test@tofu.local")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&main_repo, &["init", "-b", "main"]);
    fs::write(main_repo.join("README.md"), "base\n").unwrap();
    git(&main_repo, &["add", "README.md"]);
    git(&main_repo, &["commit", "-m", "initial"]);
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            writer_wt.to_str().unwrap(),
            "-b",
            "feat/test-submit",
        ],
    );
    fs::write(writer_wt.join("feature.txt"), "verified work\n").unwrap();
    git(&writer_wt, &["add", "feature.txt"]);
    git(&writer_wt, &["commit", "-m", "add feature"]);

    let wt_port = ProductionToolPort::new(writer_wt.clone(), OWNER_ID, "wt-task", None, None)
        .with_storage(Arc::clone(&client), "conv-wt-1");
    let sub = expect_json_ok(
        call_port(
            &wt_port,
            "integration_submit",
            json!({"summary": "Added feature.txt and verified tests"}),
        ),
        "integration_submit",
    );
    assert_eq!(sub["submitted"], true);
    assert_eq!(sub["summary"], "Added feature.txt and verified tests");
    assert!(sub["sourceTip"].as_str().is_some_and(|s| s.len() == 40));

    // Empty summary rejected before entry
    let bad_sub = expect_error_text(
        call_port(&wt_port, "integration_submit", json!({"summary": "  "})),
        "integration_submit empty summary",
    );
    assert!(bad_sub.contains("non-empty 'summary'"), "{bad_sub}");

    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
