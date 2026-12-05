//! Public cache reopen against SQLite's SQL Sidecar and the in-process TofuDB authority.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const CACHE: &str = "/api/v4/paper/report/cache";
const LOOKUP: &str = "/api/v4/paper/report/lookup";
const MONOLINGUAL_HASH: &str = "89a5ad6ff2518ec179fbe329447f2d06";
const HASH: &str = "b0feefd65b2f047442d150a3b25219f7";
const FIGURE: &str = "fig_01_p1.png";
const OTHER_FIGURE: &str = "fig_02_p1.png";
const FOREIGN_HASH: &str = "b83a626b680b4c358b5b9908a1577ee2";

#[test]
fn public_paper_report_cache_from_sqlite() {
    let root = scratch("paper-cache-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed(|body, id| {
        sidecar.seed("paper.report.upsert", body, id);
    });
    sidecar.seed("paper.library.put", library_row(), "library-paper");
    verify_cache(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    );
}

#[test]
fn public_paper_report_cache_from_tofu_db() {
    let root = scratch("paper-cache-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_database(Some(database.clone()));
    let foreign = authority_with_owner(Some(database), 2);
    let clients = [(1, &owner), (2, &foreign)].map(|(id, endpoint)| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            endpoint.port,
            TOKEN.as_bytes(),
            id,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    });
    seed(|body, id| {
        let client = &clients[body["user_id"].as_u64().unwrap() as usize - 1];
        let saved = client
            .command("paper.report.upsert", body.as_object(), Some(id), None)
            .unwrap();
        assert_eq!(saved["saved"], true);
    });
    clients[0]
        .command(
            "paper.library.put",
            library_row().as_object(),
            Some("library-paper"),
            None,
        )
        .unwrap();
    verify_cache(
        root,
        json!({
            "host":"127.0.0.1","port":owner.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
    );
}

fn library_row() -> Value {
    json!({
        "id":"paper-cache-library-row", "user_id":1, "paper_hash":HASH,
        "title":"Known owned title", "created_at":1, "updated_at":1
    })
}

fn seed(mut save: impl FnMut(Value, &str)) {
    for (owner, hash, language, report, meta, id) in [
        (
            1,
            HASH,
            "en",
            "# Owned study\n\n## Findings\n\nStored observation.",
            json!({"terminologyAudit":{"pending":true},"revision":7}),
            "owned-en",
        ),
        (1, HASH, "zh", "保存的研究结论。", json!({}), "owned-zh"),
        (
            1,
            HASH,
            "insight:en",
            "Structured observations",
            json!({"items":{"novelty":"saved observation"},"usage":{"input":42}}),
            "insight-en",
        ),
        (
            1,
            HASH,
            "termfill:en",
            "## Glossary\n\nA persisted companion.",
            json!({}),
            "termfill-en",
        ),
        (
            1,
            HASH,
            "checkpoints:en",
            "",
            json!({"items":[{"id":"checkpoint-1"}]}),
            "checkpoints-en",
        ),
        (
            1,
            MONOLINGUAL_HASH,
            "zh",
            "# 单语报告\n\n保存的报告。",
            json!({}),
            "monolingual-zh",
        ),
        (
            1,
            MONOLINGUAL_HASH,
            "checkpoints:zh",
            "",
            json!({"items":[{"id":"zh-cp"}]}),
            "monolingual-checkpoints",
        ),
        (2, HASH, "en", "# Other owner's body", json!({}), "other-en"),
        (
            2,
            FOREIGN_HASH,
            "en",
            "# Private report",
            json!({}),
            "other-private",
        ),
        (
            1,
            HASH,
            "review:neurips:en",
            "# Peer review\n\n![Figure 1](/api/paper/images/supplied/ignore.png)",
            json!({}),
            "owned-review",
        ),
    ] {
        save(
            json!({
                "user_id":owner, "paper_hash":hash, "lang":language, "report":report,
                "model":"fixture-model", "meta":meta, "created_at":10,
            }),
            id,
        );
    }
}

fn verify_cache(root: PathBuf, connection: Value) {
    let image_dir = root.join("uploads/papers/images").join(HASH);
    std::fs::create_dir_all(&image_dir).unwrap();
    let figure = format!("/api/paper/images/{HASH}/{FIGURE}");
    let png = [
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R', 0,
        0, 0, 1, 0, 0, 0, 1, 8, 4, 0, 0, 0, 0xB5, 0x1C, 0x0C, 2, 0, 0, 0, 0x0B, b'I', b'D', b'A',
        b'T', 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0, 1, 5, 1, 1, 0x27, 0x18, 0xE3, 0x66, 0, 0, 0,
        0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];
    std::fs::write(image_dir.join(FIGURE), png).unwrap();
    std::fs::write(root.join("unrelated-private-file"), png).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        root.join("unrelated-private-file"),
        image_dir.join(OTHER_FIGURE),
    )
    .unwrap();
    let mut manifest = json!({
        "version":8, "complete":true, "selection":{"max_images":null}, "images":[
            {"url":figure,"caption":"Figure 1. Local result","page":1},
            {"url":format!("/api/paper/images/{HASH}/{OTHER_FIGURE}"),"caption":"Symlink","page":1},
            {"url":format!("/api/paper/images/{FOREIGN_HASH}/{FIGURE}"),"caption":"Foreign image","page":1},
        ],
    });
    let manifest_path = image_dir.join("manifest.json");
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    let server = start_server_at_connection(root, connection.clone(), |_, _| {});
    let reopen = |hash: &str, lang: &str| {
        let response = request_with_body(
            server.address,
            "POST",
            CACHE,
            None,
            &json!({"paper_hash":hash,"lang":lang}).to_string(),
        );
        json_response(&response, 200)["data"].clone()
    };
    let en = reopen(HASH, "en");
    assert_eq!(en["cached"], true, "{en}");
    assert_eq!(en["paper_hash"], HASH);
    assert_eq!(en["lang"], "en");
    assert_eq!(en["meta"], json!({"terminologyAudit":null,"revision":7}));
    assert_eq!(en["insight"]["items"]["novelty"], "saved observation");
    assert_eq!(
        en["checkpoints"],
        json!({"items":[{"id":"checkpoint-1"}],"lang":"en"})
    );
    let markdown = en["report"].as_str().unwrap();
    assert!(markdown.starts_with("# Owned study"), "{markdown}");
    assert!(markdown.contains("A persisted companion."));
    assert!(!markdown.contains("Other owner"));
    assert!(markdown.contains(&figure), "{markdown}");
    assert!(!markdown.contains(OTHER_FIGURE), "{markdown}");
    assert!(!markdown.contains(FOREIGN_HASH), "{markdown}");
    let media = request_with_body_bytes(server.address, "GET", &figure, None, "");
    let body_offset = media
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap()
        + 4;
    assert!(
        media.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&media)
    );
    assert_eq!(&media[body_offset..], png);
    assert!(get(
        server.address,
        &format!("/api/paper/images/{HASH}/{OTHER_FIGURE}")
    )
    .starts_with("HTTP/1.1 404 "));
    assert!(get(
        server.address,
        &format!("/api/paper/images/{FOREIGN_HASH}/{FIGURE}")
    )
    .starts_with("HTTP/1.1 404 "));
    let from_text = request_with_body(
        server.address,
        "POST",
        CACHE,
        None,
        &json!({"paper_text":" Paper fixture "}).to_string(),
    );
    assert_eq!(json_response(&from_text, 200)["data"], en);
    let lookup = |body: Value| {
        let response = request_with_body(server.address, "POST", LOOKUP, None, &body.to_string());
        json_response(&response, 200)["data"].clone()
    };
    assert_eq!(
        lookup(json!({"paper_hash":HASH,"lang":"en","include_cache":true})),
        en
    );
    assert_eq!(
        lookup(json!({"paper_text":" Paper fixture ","lang":"en","include_cache":true})),
        en
    );
    let fallback = lookup(json!({"paper_hash":MONOLINGUAL_HASH,"lang":"en","include_cache":true}));
    assert_eq!(fallback["lang"], "zh");
    assert!(fallback["report"]
        .as_str()
        .unwrap()
        .starts_with("# 单语报告"));
    assert_eq!(fallback["checkpoints"]["items"][0]["id"], "zh-cp");
    for body in [
        json!({"paper_hash":MONOLINGUAL_HASH,"lang":"review:neurips:en","include_cache":true}),
        json!({"paper_hash":FOREIGN_HASH,"lang":"en","include_cache":true}),
        json!({"paper_hash":HASH,"lang":"en"}),
    ] {
        assert_eq!(lookup(body), json!({"ok":false}));
    }
    let review = reopen(HASH, "review:neurips:en");
    assert!(!review["report"]
        .as_str()
        .unwrap()
        .contains("/api/paper/images/"));
    assert!(review.get("checkpoints").is_none());
    assert!(review.get("insight").is_none());
    manifest["complete"] = json!(false);
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    assert!(!reopen(HASH, "en")["report"]
        .as_str()
        .unwrap()
        .contains(&figure));
    let zh = reopen(HASH, "zh");
    assert_eq!(zh["lang"], "zh");
    assert!(zh["report"]
        .as_str()
        .unwrap()
        .starts_with("# Known owned title"));
    assert!(zh["report"].as_str().unwrap().contains("保存的研究结论"));
    assert!(zh.get("insight").is_none());
    assert!(get(server.address, &figure).starts_with("HTTP/1.1 404 "));
    assert_eq!(reopen(HASH, "fr"), json!({"ok":false}));
    assert_eq!(reopen(FOREIGN_HASH, "en"), json!({"ok":false}));
    if connection["backend"] == "sqlite" {
        let file = manifest_path
            .parent()
            .unwrap()
            .join("cache-fixture-scope.json");
        std::fs::write(&file, connection.to_string()).unwrap();
        let client = StorageV2Client::new(read_connection_file(&file).unwrap()).unwrap();
        let payload = json!({"paper_hash":HASH,"preferred_lang":"en"});
        let bound = client
            .query("paper.report.reopen", payload.as_object(), None, None)
            .unwrap();
        assert_eq!(bound["report"]["user_id"], 1);
        for claims in [
            json!({"user_id":2}),
            json!({"user_id":1,"tenant_id":"other"}),
            json!({"user_id":null}),
        ] {
            let mut payload = payload.as_object().unwrap().clone();
            payload.extend(claims.as_object().unwrap().clone());
            let refusal = client.query("paper.report.reopen", Some(&payload), None, None);
            assert_eq!(refusal.unwrap_err().code, "database_forbidden", "{claims}");
        }
    }
}
