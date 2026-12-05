//! Verify persisted direction discovery through the two selected authorities.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_research::research::records_action::direction_read_candidates;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_research_direction_reads_return_owned_artifacts() {
    verify(true);
}

#[test]
fn tofudb_research_direction_reads_return_owned_artifacts() {
    verify(false);
}

#[test]
fn research_direction_reads_do_not_present_invalid_storage_replies_as_empty() {
    let authority = fake_authority();
    let root = scratch("research-direction-invalid-storage");
    let server = start_server_in(root, authority.port, |_, _| {});
    for path in [
        "/api/v4/research/lookup?direction=Owned%20scope",
        "/api/v4/research/list",
    ] {
        let reply = json_response(&request(server.address, "GET", path), 500);
        assert_eq!(reply["code"], "internal_error");
    }
}

fn verify(sqlite: bool) {
    let root = scratch(if sqlite {
        "sqlite-research-direction"
    } else {
        "tofudb-research-direction"
    });
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        let db = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
        ));
        (
            authority_with_owner(Some(db.clone()), 1),
            authority_with_owner(Some(db), 2),
        )
    });
    let connection = if let Some(sidecar) = &sidecar {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().0.port,"token":TOKEN,
            "ownerId":1,"tenantId":1})
    };
    let seed = |owner, operation: &str, payload: Value, command_id: &str| {
        if let Some(sql) = &sidecar {
            sql.seed(operation, payload, command_id);
        } else {
            let authorities = native.as_ref().unwrap();
            let port = if owner == 1 {
                authorities.0.port
            } else {
                authorities.1.port
            };
            let client = StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                TOKEN.as_bytes(),
                owner,
                Some(1),
            ))
            .unwrap();
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
                .command(operation, payload.as_object(), Some(command_id), None)
                .unwrap();
        }
    };
    let owned = "Owned + exact direction";
    let foreign = "Foreign direction";
    let owned_hash = &direction_read_candidates(owned)[0].0;
    let foreign_hash = &direction_read_candidates(foreign)[0].0;
    for (owner, direction, hash, lang, kind, report) in [
        (
            1,
            owned,
            owned_hash,
            "en",
            "survey",
            "The exact English survey",
        ),
        (1, owned, owned_hash, "en", "ideate", ""),
        (1, owned, owned_hash, "zh", "survey", "独立中文综述"),
        (
            2,
            foreign,
            foreign_hash,
            "en",
            "survey",
            "Another owner's source",
        ),
    ] {
        let payload = json!({"user_id":owner,"paper_hash":hash,"lang_key":format!("{kind}:{lang}"),
            "created_at":100,"report":report,"meta":{"kind":kind,"direction":direction,
                "open_gaps":{"open_gaps":[{"id":"owned-gap"}]},"accepted":[{"id":"owned-idea"}],
                "rejected":[{"id":"rejected-idea","scores":{"novelty":2}}]}});
        let command_id = format!("direction-fixture-{owner}-{kind}-{lang}");
        seed(owner, "research.artifact.upsert", payload, &command_id);
    }
    for (owner, task, status) in [
        (1, "legacy-closed", "done"),
        (1, "legacy-stale", "running"),
        (2, "legacy-foreign", "done"),
    ] {
        let mut record = json!({"schema_version":1,"task_id":task,"direction":owned,"lang":"en",
            "status":status,"created_at":100,"updated_at":111,"request":{"internal":"historical private inputs"}});
        let summary = record
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.as_str() != "request")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<serde_json::Map<_, _>>();
        record["checkpoint"] = json!({"stages":{"harvest":{"artifact":{"discovery":{"papers":[
            {"arxivId":"2210.00001","paperId":"paper-one","title":"Archived source one"},
            {"arxivId":"2210.00002","paperId":"paper-two","title":"Archived source two"}
        ],"citation_edges":[{"from":"paper-one","to":"paper-two","relation":"cites"},
            {"from":"paper-one","to":"unknown","relation":"cites"}]}}}}});
        if status == "running" {
            record["checkpoint"]["stages"]["survey"]["error"] = json!("Historical interruption");
        }
        seed(
            owner,
            "record.put",
            json!({"namespace":"research.runs.v1","key":format!("{owner}:{task}"),
            "expected_version":0,"value":record}),
            task,
        );
        seed(
            owner,
            "record.put",
            json!({"namespace":"research.run_index.v1","key":format!("{owner}:9999999999899:{task}"),
            "expected_version":0,"value":summary}),
            &format!("{task}-index"),
        );
    }
    let server = start_server_at_connection(root, connection, |_, _| {});
    let get = |path| json_response(&request(server.address, "GET", path), 200)["data"].clone();
    let exact = get("/api/v4/research/lookup?direction=Owned%20%2B%20exact%20direction&lang=en");
    assert_eq!(exact["found"], true);
    assert_eq!(exact["survey_md"], "The exact English survey");
    assert_eq!(exact["open_gaps"]["open_gaps"][0]["id"], "owned-gap");
    assert_eq!(exact["accepted"][0]["id"], "owned-idea");
    assert_eq!(exact["rejected"][0]["scores"]["novelty"], 2);
    let zh = get("/api/v4/research/lookup?direction=Owned%20%2B%20exact%20direction&lang=zh");
    assert_eq!(zh["survey_md"], "独立中文综述");
    assert_eq!(zh["accepted"], json!([]));
    assert_eq!(
        get("/api/v4/research/lookup?direction=Foreign%20direction")["found"],
        false
    );
    json_response(
        &request(
            server.address,
            "GET",
            "/api/v4/research/lookup?direction=Owned%20%2B%20exact%20direction&lang=en%3Azh",
        ),
        400,
    );
    let listed = get("/api/v4/research/list?limit=2");
    assert_eq!(listed["total"], 2);
    assert!(listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["direction"] == owned));
    assert!(listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["lang"] == "en" && item["accepted"] == 1));

    let completed = get("/api/v4/research/records/legacy-closed")["record"].clone();
    assert_eq!(completed["status"], "done");
    assert_eq!(completed["papers"][0]["title"], "Archived source one");
    assert_eq!(completed["citation_edges"].as_array().unwrap().len(), 1);
    assert_eq!(completed["citation_edges"][0]["to"], "paper-two");
    assert!(completed.get("request").is_none() && completed.get("checkpoint").is_none());
    let interrupted = get("/api/v4/research/records/legacy-stale")["record"].clone();
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["resumable"], false);
    assert_eq!(interrupted["failed_stage"], "survey");
    assert_eq!(interrupted["error"], "Historical interruption");
    assert!(interrupted.get("request").is_none() && interrupted.get("checkpoint").is_none());
    assert_eq!(
        get("/api/v4/research/records/legacy-foreign")["record"],
        Value::Null
    );
    let records = get("/api/v4/research/records");
    assert_eq!(records["total"], 2);
    let listed = records["items"].as_array().unwrap();
    assert!(listed
        .iter()
        .any(|record| record["task_id"] == "legacy-stale" && record["status"] == "interrupted"));
    assert!(listed
        .iter()
        .any(|record| record["task_id"] == "legacy-closed" && record["status"] == "done"));

    if sqlite {
        let fixture = server
            .data_dir
            .parent()
            .unwrap()
            .join("storage-connection.json");
        let client =
            StorageV2Client::new(tofu_storage_client::read_connection_file(&fixture).unwrap())
                .unwrap();
        for (operation, scope) in [
            (
                "research.artifacts.get",
                json!({"user_id":2,"paper_hash":foreign_hash,"lang":"en"}),
            ),
            (
                "research.artifacts.get",
                json!({"user_id":1,"paper_hash":"invalid","lang":"en"}),
            ),
            (
                "research.artifacts.get",
                json!({"user_id":1,"paper_hash":owned_hash,"lang":"en","tenant_id":"outside"}),
            ),
            (
                "research.artifacts.get",
                json!({"user_id":1,"paper_hash":owned_hash,"lang":"en:zh"}),
            ),
            ("research.directions.list", json!({"user_id":2,"limit":2})),
        ] {
            let denied = client
                .query(operation, scope.as_object(), None, None)
                .unwrap_err();
            assert_eq!(denied.code, "database_forbidden");
        }
    }
}
