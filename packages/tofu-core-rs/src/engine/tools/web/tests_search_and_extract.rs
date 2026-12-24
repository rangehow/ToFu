use std::io::{Read, Write};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use tofu_resource_fabric::network::public_page::PublicWebRead;

use crate::engine::cancel::CancelToken;
use crate::engine::tools::web_archive::EvidenceArchive;
use crate::engine::types::ToolRun;

use super::extract::*;
use super::fetch_tool::*;
use super::http_fetch::*;
use super::http_wire::*;
use super::search_tool::*;
use super::tests_archive_and_recovery::*;
use super::*;

#[cfg(target_os = "linux")]
#[test]
fn web_fetch_keeps_batch_evidence_and_opens_only_valid_home_reviews() {
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        changes::{PublicWebReview, PublicWebReviewReason},
        network::{
            public_page::{PublicPage, PublicPageReply},
            relay_socket::socket_address,
        },
        NodeId,
    };

    let root = archive_root("web-shared-review");
    std::fs::create_dir_all(&root).unwrap();
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let unavailable = tokio::net::TcpSocket::new_v4().unwrap();
    unavailable.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let proxy = format!("http://{}", unavailable.local_addr().unwrap());
    let cached = "https://assets.example/cached";
    let pending = "https://assets.example/pending";
    let other = "https://assets.example/other";
    let home = NodeId::parse("home").unwrap();
    let review = PublicWebReview::new(
        &PublicPage::parse(pending).unwrap(),
        &home,
        &home,
        PublicWebReviewReason::ShareMissing,
    );
    let expected = review.advice();
    let peer = thread::spawn(move || {
        for _ in 0..5 {
            let (mut socket, _) = relay.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 10];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
            let mut url = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            socket.read_exact(&mut url).unwrap();
            let reply = match std::str::from_utf8(&url).unwrap() {
                address if address == cached => PublicWebRead::Response(PublicPageReply {
                    status: 200,
                    content_type: "text/plain".into(),
                    location: None,
                    truncated: false,
                    body_b64: base64::engine::general_purpose::STANDARD.encode("Fresh shared text"),
                }),
                address if address == pending || address == other => {
                    PublicWebRead::ApprovalRequired {
                        review: review.clone(),
                    }
                }
                address => panic!("unexpected requested URL {address}"),
            };
            serde_json::to_writer(socket, &reply).unwrap();
        }
    });
    let config = WebToolConfig {
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.clone(),
            owner: 7,
        }),
        proxy_url: Some(proxy),
        wayback_endpoint: String::new(),
        wayback_cdx_endpoint: String::new(),
        ..WebToolConfig::default()
    };
    EvidenceArchive::open(&config)
        .unwrap()
        .record(
            cached,
            cached,
            "Old title",
            "",
            "Old cached text",
            "fixture",
            "",
            "direct",
            "",
        )
        .unwrap();
    let cancel = CancelToken::new();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_web_fetch(
        &config,
        &json!({"urls":[cached, pending, pending]}),
        &cancel,
        true,
    )
    else {
        panic!("the batch must retain its successful response");
    };
    let result: Value = serde_json::from_str(&output)
        .unwrap_or_else(|err| panic!("missing batch review envelope: {err}: {output}"));
    assert_eq!(result["service_reviews"], json!([expected]));
    assert!(result["output"]
        .as_str()
        .unwrap()
        .contains("Fresh shared text"));
    assert!(!result["output"]
        .as_str()
        .unwrap()
        .contains("Old cached text"));
    for (url, can_review) in [(pending, false), (other, true)] {
        assert!(matches!(
            tool_web_fetch(&config, &json!({"url":url}), &cancel, can_review),
            ToolRun::Finished { output, is_error: true } if !output.contains("review_request"),
        ));
    }
    peer.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn named_http_read_exposes_only_the_requested_home_review() {
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::{socket_address, PUBLIC_STREAM_FRAME, PUBLIC_STREAM_REVIEW_STATUS},
        workspace_execution::NamedServiceReview,
        NodeId, ServiceId,
    };

    let root = archive_root("named-http-review");
    std::fs::create_dir_all(&root).unwrap();
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let service = "tofu://service/fixtures";
    let id = ServiceId::parse("fixtures").unwrap();
    let review =
        NamedServiceReview::for_offer(id.clone(), NodeId::parse("home").unwrap(), "a".repeat(64));
    let other = NamedServiceReview::for_offer(id, NodeId::parse("other").unwrap(), "a".repeat(64));
    let expected = review.advice();
    let peer = thread::spawn(move || {
        for reply in [&review, &review, &review, &other] {
            let (mut socket, _) = relay.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 10];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
            let mut request = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            socket.read_exact(&mut request).unwrap();
            assert_eq!(request[0], PUBLIC_STREAM_FRAME);
            assert_eq!(&request[1..], service.as_bytes());
            socket.write_all(&[PUBLIC_STREAM_REVIEW_STATUS]).unwrap();
            serde_json::to_writer(socket, reply).unwrap();
        }
    });
    let config = WebToolConfig {
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.clone(),
            owner: 7,
        }),
        ..WebToolConfig::default()
    };
    EvidenceArchive::open(&config)
        .unwrap()
        .record(
            service,
            service,
            "Fixture title",
            "",
            "Former private response",
            "fixture",
            "",
            "shared",
            "",
        )
        .unwrap();
    let cancel = CancelToken::new();
    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_web_fetch(&config, &json!({"url":service}), &cancel, true)
    else {
        panic!("The read must wait for the owner");
    };
    let result: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(result["code"], "web_read_approval_required");
    assert_eq!(result["service_reviews"], json!([expected]));
    assert!(!output.contains("Former private response"));

    let mut staged = Vec::new();
    let Err(HttpFetchError::SharedRouteApproval { review, .. }) =
        download_to(&config, service, &mut staged, &cancel)
    else {
        panic!("The download must wait for the owner");
    };
    assert_eq!(review.advice(), expected);
    assert!(staged.is_empty());
    for can_review in [false, true] {
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_web_fetch(&config, &json!({"url":service}), &cancel, can_review)
        else {
            panic!("A review is not a response");
        };
        assert!(!output.contains("review_request"));
    }
    peer.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_answers_when_search_returns_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let (base, server) = spawn_status_fixture(
        move |path, base, _| {
            if path.starts_with("/search") {
                let index = seen.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                        ),
                    )
                } else {
                    (200, "application/json".into(), "{\"results\":[]}".into())
                }
            } else {
                (
                    200,
                    "text/html".into(),
                    "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                )
            }
        },
        2,
    );
    let root = archive_root("offline");
    let config = archive_config(&base, &root);
    let first = tool_web_search(
        &config,
        None,
        &json!({
            "query": "controlling value",
            "max_chars": 8000,
        }),
        &CancelToken::new(),
    );
    assert!(
        matches!(
            first,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{first:?}"
    );
    let second = tool_web_search(
        &config,
        None,
        &json!({
            "query": "controlling value",
            "max_chars": 8000,
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "repeat query used the network"
    );
    let ToolRun::Finished {
        output,
        is_error: false,
    } = second
    else {
        panic!("{second:?}");
    };
    assert!(output.contains("Source: archive"), "{output}");
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn stale_cache_survives_an_unreadable_source() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let reads = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&reads);
    let (base, server) = spawn_status_fixture(
        move |path, base, _| {
            if path.starts_with("/search") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                    ),
                )
            } else {
                let index = seen.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                    )
                } else {
                    (403, "text/plain".into(), "blocked".into())
                }
            }
        },
        4,
    );
    let root = archive_root("stale");
    let config = archive_config(&base, &root);
    let first = tool_web_search(
        &config,
        None,
        &json!({
            "query": "controlling value",
            "max_chars": 8000,
        }),
        &CancelToken::new(),
    );
    assert!(
        matches!(
            first,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{first:?}"
    );
    let second = tool_web_search(
        &config,
        None,
        &json!({
            // A new facet keeps the exact archive preflight from answering,
            // so this exercises the stale-cache fallback.
            "query": "controlling value documented",
            "max_chars": 8000,
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = second
    else {
        panic!("{second:?}");
    };
    assert!(
        output.contains("Source: cache (source unreadable)"),
        "{output}"
    );
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn standard_search_reads_results_and_returns_exact_evidence() {
    let (base, server) = spawn_search_fixture(
        |path, base| {
            if path.starts_with("/search") {
                (
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"WCAG target size\",\"url\":\"{base}/doc\",\"snippet\":\"Target size is 24 by 24 CSS pixels.\"}}]}}"
                    ),
                )
            } else {
                (
                    "text/html".into(),
                    "<html><body><article><h1>WCAG target size</h1><p>The default target size is 24 by 24 CSS pixels.</p><p>Other unrelated material.</p></article></body></html>".into(),
                )
            }
        },
        2,
    );
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({
            "query": "WCAG target size",
            "max_chars": 8_000,
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(output.contains("## Evidence dossier"), "{output}");
    let dossier = output.split("## Search receipt").next().unwrap();
    assert!(dossier.contains("24 by 24 CSS pixels"), "{output}");
    assert!(dossier.contains("Coverage:"), "{output}");
    assert!(output.contains("## Search receipt"), "{output}");
}

#[test]
fn deep_search_follows_one_query_relevant_source_link() {
    let (base, server) = spawn_search_fixture(
        |path, base| {
            if path.starts_with("/search") {
                (
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"Official portal\",\"url\":\"{base}/portal\",\"snippet\":\"Official documentation.\"}}]}}"
                    ),
                )
            } else if path == "/portal" {
                (
                    "text/html".into(),
                    format!(
                        "<html><body><article><h1>Official portal</h1><p>This portal links to the controlling text.</p><p><a href=\"{base}/doc\">official target fact</a></p></article></body></html>"
                    ),
                )
            } else {
                (
                    "text/html".into(),
                    "<html><body><article><h1>Controlling text</h1><p>The official target fact is 42 units.</p></article></body></html>".into(),
                )
            }
        },
        3,
    );
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({
            "query": "official target fact",
            "depth": "deep",
            "max_chars": 8_000,
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(
        output.contains("The official target fact is 42 units."),
        "{output}"
    );
    assert!(output.contains(&format!("Via: {base}/portal")), "{output}");
}

#[test]
fn scan_search_keeps_discovery_only() {
    let (base, server) = spawn_search_fixture(
        |path, base| {
            assert!(path.starts_with("/search"), "{path}");
            (
                "application/json".into(),
                format!(
                    "{{\"results\":[{{\"title\":\"A result\",\"url\":\"{base}/doc\",\"snippet\":\"Discovery snippet.\"}}]}}"
                ),
            )
        },
        1,
    );
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({"query": "anything", "depth": "scan"}),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(!output.contains("## Evidence dossier"), "{output}");
    assert!(output.contains("Discovery snippet."), "{output}");
}

#[test]
fn fetch_outline_and_section_reads_are_addressable() {
    let body = b"Lead paragraph.\n\n# Alpha\n\nAlpha body.\n\n## Beta\n\nBeta body.\n\n# Gamma\n\nGamma body.";
    let outline = project_web_response(
        response("text/plain", body),
        None,
        4_000,
        &CancelToken::new(),
        true,
        &[],
    );
    let ToolRun::Finished {
        output,
        is_error: false,
    } = outline
    else {
        panic!("{outline:?}");
    };
    assert!(output.contains("Sections: 4"), "{output}");
    assert!(output.contains("[2] Alpha"), "{output}");
    assert!(output.contains("[3] Beta"), "{output}");
    assert!(output.contains("Use web_fetch with sections"), "{output}");

    let selected = project_web_response(
        response("text/plain", body),
        None,
        4_000,
        &CancelToken::new(),
        false,
        &[3],
    );
    let ToolRun::Finished {
        output,
        is_error: false,
    } = selected
    else {
        panic!("{selected:?}");
    };
    assert!(output.contains("Beta body."), "{output}");
    assert!(!output.contains("Alpha body."), "{output}");
    assert!(!output.contains("Gamma body."), "{output}");
}

#[test]
fn focused_excerpts_disclose_that_original_passages_were_omitted() {
    let body = format!(
        "{}\n\nThe controlling evidence is Article 113 in the original journal.\n\n{}",
        "Unrelated publication details. ".repeat(100),
        "Additional unrelated text. ".repeat(100),
    );
    let result = project_web_response(
        response("text/plain", body.as_bytes()),
        Some("Article 113 original journal"),
        350,
        &CancelToken::new(),
        false,
        &[],
    );
    assert!(
        matches!(result, ToolRun::Finished { is_error: false, output }
        if output.contains("query-focused excerpts") && output.contains("Article 113"))
    );
}

#[test]
fn extracts_text_from_pdf_stream_and_ooxml_docx_zip() {
    // 1. Minimal PDF with `BT (Hello ToFu Studio PDF) Tj ET` stream
    let pdf = b"%PDF-1.4\n1 0 obj << /Length 34 >>\nstream\nBT (Hello ToFu Studio PDF) Tj ET\nendstream\nendobj\n%%EOF";
    let extracted = extract_pdf_text_bytes(pdf).expect("PDF text extracted");
    assert!(extracted.contains("Hello ToFu Studio PDF"));
    // Unreadable binary PDF must stay fail-closed (None).
    assert!(extract_pdf_text_bytes(b"%PDF-1.7\nunreadable-stream").is_none());

    // 2. Minimal uncompressed ZIP carrying `word/document.xml`
    let xml = b"<w:document><w:body><w:p><w:r><w:t>Hello ToFu DOCX</w:t></w:r></w:p></w:body></w:document>";
    let name = b"word/document.xml";
    let mut zip = Vec::new();
    zip.extend_from_slice(b"PK\x03\x04");
    zip.extend_from_slice(&20u16.to_le_bytes()); // version
    zip.extend_from_slice(&0u16.to_le_bytes()); // flags
    zip.extend_from_slice(&0u16.to_le_bytes()); // method = store
    zip.extend_from_slice(&0u16.to_le_bytes()); // mod time
    zip.extend_from_slice(&0u16.to_le_bytes()); // mod date
    zip.extend_from_slice(&0u32.to_le_bytes()); // crc
    zip.extend_from_slice(&(xml.len() as u32).to_le_bytes()); // comp size
    zip.extend_from_slice(&(xml.len() as u32).to_le_bytes()); // uncomp size
    zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
    zip.extend_from_slice(name);
    zip.extend_from_slice(xml);

    let docx_text = extract_ooxml_text_bytes(&zip).expect("DOCX text extracted");
    assert_eq!(docx_text, "Hello ToFu DOCX");
}
