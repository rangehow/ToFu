//! Short PDF shelf filtering and fenced cleanup through both storage authorities.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const LIBRARY: &str = "/api/v4/paper/library";

#[test]
fn sqlite_paper_shelf_filters_stubs_without_losing_short_pdfs() {
    let root = scratch("paper-shelf-pdfs-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed(&root, |body, id| {
        sidecar.seed("paper.library.put", body, id)
    });
    verify(
        root,
        json!({
            "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":1,
        }),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_paper_shelf_filters_stubs_without_losing_short_pdfs() {
    let root = scratch("paper-shelf-pdfs-tofudb");
    let daemon = start_native_authority(&root, false);
    let port = daemon.address.port();
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed(&root, |body, id| {
        client
            .command("paper.library.put", body.as_object(), Some(id), None)
            .unwrap()
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1,"tenantId":1}),
    );
}

fn synthetic_pdf(page_stream: &str) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{page_stream}endstream",
            page_stream.len()
        ),
    ]
    .into_iter()
    .enumerate()
    {
        offsets.push(pdf.len());
        write!(&mut pdf, "{} 0 obj\n{body}\nendobj\n", index + 1).unwrap();
    }
    let xref = pdf.len();
    pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(&mut pdf, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        &mut pdf,
        "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    )
    .unwrap();
    pdf
}

fn legacy_paper_id() -> String {
    "p".repeat(240)
}

fn seed(root: &Path, put: impl Fn(Value, &str) -> Value) {
    let papers = root.join("uploads/papers");
    std::fs::create_dir_all(&papers).unwrap();
    let short = synthetic_pdf("q\nQ\n");
    assert!(short.len() < 2048);
    let long = synthetic_pdf(&format!("%{}\nq\nQ\n", " ".repeat(2048)));
    assert!(long.len() > 2048);
    let xref = short.windows(5).position(|part| part == b"xref\n").unwrap();
    let legacy_id = legacy_paper_id();
    for (id, filename, bytes) in [
        ("short-paper", "short.pdf", short.as_slice()),
        ("truncated-paper", "truncated.pdf", &short[..xref]),
        (
            legacy_id.as_str(),
            "envelope-only.pdf",
            b"%PDF-1.4\n%%EOF\n",
        ),
        ("regular-paper", "regular.pdf", long.as_slice()),
    ] {
        std::fs::write(papers.join(filename), bytes).unwrap();
        put(
            json!({
                "id":id,"user_id":1,"title":id,"pdf_filename":filename,
                "parsed_text":"Synthetic public PDF fixture","page_count":1,"created_at":1,"updated_at":1,
            }),
            filename,
        );
    }
    put(
        json!({
            "id":"arxiv-sibling","user_id":1,"title":"Arxiv sibling","arxiv_id":"2210.00471",
            "created_at":1,"updated_at":1,
        }),
        "arxiv-sibling",
    );
    put(
        json!({
            "id":"missing-paper","user_id":1,"title":"Temporarily missing",
            "pdf_filename":"missing.pdf","created_at":1,"updated_at":1,
        }),
        "missing-paper",
    );
}

fn verify(root: PathBuf, connection: Value) {
    let papers = root.join("uploads/papers");
    let connection_file = root.join("storage-connection.json");
    let server = start_server_at_connection(root, connection, |_, _| {});
    let read = |id: &str| get(server.address, &format!("{LIBRARY}/{id}"));
    let short = json_response(&read("short-paper"), 200);
    assert_eq!(short["data"]["paper"]["pdfFilename"], "short.pdf");
    json_response(&read("truncated-paper"), 404);
    json_response(&read(&legacy_paper_id()), 400);

    for path in [LIBRARY.to_owned(), format!("{LIBRARY}/summaries")] {
        let result = json_response(&get(server.address, &path), 200);
        let mut ids: Vec<_> = result["data"]["papers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["arxiv-sibling", "regular-paper", "short-paper"]);
    }
    assert!(papers.join("truncated.pdf").is_file());
    assert!(papers.join("envelope-only.pdf").is_file());

    let client = tofu_front_host::storage_auth::open_storage_client(&connection_file, 1).unwrap();
    let lookup_legacy = || {
        client
            .query(
                "paper.library.get",
                json!({"id":legacy_paper_id(),"user_id":1}).as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(lookup_legacy()["pdfFilename"], "envelope-only.pdf");
    let stale = json!({
        "id":"short-paper","user_id":1,
        "expected_reference":{"pdf_filename":"short.pdf","paper_hash":"","updated_at":0}
    });
    let outcome = client
        .command(
            "paper.library.delete",
            stale.as_object(),
            Some("stale-prune-scope"),
            None,
        )
        .unwrap();
    assert_eq!(outcome["deleted"], false);
    json_response(&read("short-paper"), 200);

    let prune = format!("{LIBRARY}/prune-broken");
    let result = json_response(&request(server.address, "POST", &prune), 200);
    assert_eq!(result["data"]["pruned"], 2);
    let mut ids = result["data"]["ids"].as_array().unwrap().clone();
    ids.sort_unstable_by_key(Value::to_string);
    assert_eq!(
        ids,
        vec![json!(legacy_paper_id()), json!("truncated-paper")]
    );
    assert!(lookup_legacy().is_null());
    json_response(&read("short-paper"), 200);
    json_response(&read("regular-paper"), 200);
    assert!(papers.join("truncated.pdf").is_file());
    std::fs::write(papers.join("missing.pdf"), synthetic_pdf("q\nQ\n")).unwrap();
    json_response(&read("missing-paper"), 200);
    assert_eq!(
        json_response(&request(server.address, "POST", &prune), 200)["data"]["pruned"],
        0
    );
}
