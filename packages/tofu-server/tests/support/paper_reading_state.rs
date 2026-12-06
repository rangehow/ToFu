//! Native browser reading-position writes against an actual retained local PDF.
use super::knowledge_batch_upload::json_response;
use super::swarm_dispatch::connect_authority;
use super::*;
use base64::Engine;
use sha2::{Digest, Sha256};

const CONVERSATION: &str = "paper-reading-fixture";
const BEARER: &str = "tofu_live_owned_paper_reading";
const FOREIGN_TENANT: &str = "tofu_live_other_tenant_paper_reading";

#[test]
fn sqlite_persists_reading_state_for_retained_paper() {
    verify(true);
}

#[test]
#[ignore = "requires standalone TofuDB in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_persists_reading_state_for_retained_paper() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("paper-reading-state");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(native.as_ref().unwrap().address.port());
        connection["tenantId"] = json!(1);
    }
    let client = connect_authority(&root, &connection);
    let seed = |operation, payload: Value, key| {
        if let Some(sql) = &sql {
            sql.seed(operation, payload, key)
        } else {
            client
                .command(operation, payload.as_object(), Some(key), None)
                .unwrap()
        }
    };
    for (key, token, tenant) in [
        ("paper-reading", BEARER, if sqlite { "" } else { "1" }),
        ("paper-reading-foreign", FOREIGN_TENANT, "2"),
    ] {
        seed(
            "credential.create",
            json!({
                "credential_id":key,"owner_user_id":1,"tenant_id":tenant,
                "name":key,"prefix":"tofu_live_","secret_hash":format!("{:x}", Sha256::digest(token)),
                "scopes":["tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            key,
        );
    }

    let project = root.join("paper");
    std::fs::create_dir(&project).unwrap();
    let tex = br"\documentclass{article}";
    std::fs::write(project.join("main.tex"), tex).unwrap();
    let document = seed(
        "paper.document.register",
        json!({"user_id":1,"source":{"source":"local","project_root":project,
            "path":"main.tex","main_file":"main.tex","label":"main.tex"}}),
        "reading-register",
    );
    let document_id = document["document_id"].as_str().unwrap();
    client
        .command(
            "conversation.create",
            json!({"conv_id":CONVERSATION,"user_id":1,
            "settings":{"projectPath":project,"paperDocument":document["source"]}})
            .as_object(),
            Some("reading-conversation"),
            None,
        )
        .unwrap();

    let generation = seed(
        "paper.document.request",
        json!({"user_id":1,"document_id":document_id,"conversation_id":CONVERSATION,
            "request_key":"reading-fixture-build"}),
        "reading-request",
    );
    let pdf = include_bytes!(
        "../../../../tests/fixtures/golden_documents/inputs/synthetic/pdf_bounded_pages.pdf"
    );
    let build_id = "5".repeat(32);
    let proof = json!({"user_id":1,"document_id":document_id,"build_id":build_id,
        "upload_id":"a".repeat(32)});
    let receipt = json!({
        "schema_version":1,"owner_user_id":1,"document_id":document_id,"build_id":build_id,
        "target":"host","source_digest":format!("{:x}",Sha256::digest(tex)),"version_verified":true,
        "main_file":"main.tex","engine":"pdflatex","toolchain":"fixture",
        "status":"success","started_at":1,"completed_at":2,"diagnostics":[],
        "artifacts":[{"name":"document.pdf","sha256":format!("{:x}",Sha256::digest(pdf)),
            "size_bytes":pdf.len()}]
    });
    let mut prepare = proof.clone();
    prepare["receipt"] = receipt.clone();
    seed("paper.artifact.prepare", prepare, "reading-prepare");
    let mut append = proof.clone();
    append["sequence"] = json!(0);
    append["data"] = json!(base64::engine::general_purpose::STANDARD.encode(pdf));
    seed("paper.artifact.append", append, "reading-append");
    seed("paper.artifact.seal", proof.clone(), "reading-seal");
    let finish = seed(
        "paper.document.finish",
        json!({"user_id":1,"document_id":document_id,"generation":generation["generation"],
            "receipt":receipt,"proof":proof}),
        "reading-finish",
    );
    assert_eq!(finish["published"], true, "{finish}");

    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "private")
                .env_remove("TOFU_PROJECT_PATH");
        })
    };
    let api = start();
    let open = |api: &RunningServer, token| {
        request_with_body(
            api.address,
            "POST",
            "/api/v4/paper/documents/open",
            Some(token),
            &json!({"conv_id":CONVERSATION,"document_id":document_id}).to_string(),
        )
    };
    let before = json_response(&open(&api, BEARER), 200);
    assert_eq!(before["data"]["document"]["build"]["receipt"], receipt);
    assert_eq!(before["data"]["document"]["reading_revision"], 0);
    let reading = format!("/api/v4/paper/documents/{document_id}/reading");
    let save = |token, body: &Value| {
        request_with_body(
            api.address,
            "POST",
            &reading,
            Some(token),
            &body.to_string(),
        )
    };
    let first = json!({"expected_revision":0,"writer_id":"b".repeat(32),"sequence":1,
        "state":{"build_id":build_id,"page":1,"fraction":0.5,"horizontal":0.25,
            "scale":1.5,"fit":false,"reading_mode":true}});
    let first_receipt = json_response(&save(BEARER, &first), 200);
    assert_eq!(
        first_receipt["data"],
        json!({"revision":1,"state":first["state"]})
    );
    let mut newer = first.clone();
    newer["sequence"] = json!(2);
    newer["state"]["page"] = json!(2);
    let newer_receipt = json_response(&save(BEARER, &newer), 200);
    assert_eq!(
        newer_receipt["data"],
        json!({"revision":2,"state":newer["state"]})
    );
    for retry in [&first, &newer] {
        assert_eq!(
            json_response(&save(BEARER, retry), 200)["data"],
            newer_receipt["data"]
        );
    }
    let mut reused_sequence = newer.clone();
    reused_sequence["state"]["page"] = json!(1);
    assert_eq!(
        json_response(&save(BEARER, &reused_sequence), 409)["code"],
        "database_conflict"
    );
    let mut stale = newer.clone();
    stale["writer_id"] = json!("c".repeat(32));
    assert_eq!(
        json_response(&save(BEARER, &stale), 409)["code"],
        "database_conflict"
    );
    stale["expected_revision"] = json!(2);
    let mut missing_build = stale.clone();
    missing_build["state"]["build_id"] = json!("6".repeat(32));
    json_response(&save(BEARER, &missing_build), 404);
    let denied = json_response(&save(FOREIGN_TENANT, &stale), 404);
    assert_eq!(denied["code"], "document_not_found");
    if sqlite {
        for (owner, tenant) in [(2, ""), (1, "2")] {
            let mut payload = stale.clone();
            payload["user_id"] = json!(owner);
            payload["tenant_id"] = json!(tenant);
            payload["document_id"] = json!(document_id);
            let denied = client
                .command(
                    "paper.document.reading",
                    payload.as_object(),
                    Some("foreign-paper-reading"),
                    None,
                )
                .unwrap_err();
            assert_eq!(denied.code, "database_forbidden");
        }
    }
    let after = json_response(&open(&api, BEARER), 200);
    assert_eq!(after["data"]["document"]["reading_revision"], 2);
    assert_eq!(after["data"]["document"]["reading"], newer["state"]);
    let persisted = client
        .query(
            "paper.document.get",
            json!({"user_id":1,"document_id":document_id}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(persisted["reading_revision"], 2);
    assert_eq!(persisted["reading"], newer["state"]);
}
