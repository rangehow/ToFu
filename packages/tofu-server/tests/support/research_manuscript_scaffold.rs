//! Deterministic Research scaffold commits through the selected workspace authority.
use super::knowledge_batch_upload::json_response;
use super::*;
use std::collections::BTreeMap;
use tofu_research::research::records_action::direction_read_candidates;

#[test]
fn sqlite_research_scaffold_preserves_sources_and_exports_the_acknowledged_zip() {
    let root = scratch("sqlite-research-manuscript-scaffold");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload, id| sql.seed(op, payload, id),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_research_scaffold_preserves_sources_and_exports_the_acknowledged_zip() {
    let root = scratch("tofudb-research-manuscript-scaffold");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let fixture = root.join("scaffold-storage.json");
    std::fs::write(&fixture, connection.to_string()).unwrap();
    let storage = tofu_front_host::storage_auth::open_storage_client(&fixture, 1).unwrap();
    verify(root, connection, |op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap()
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let direction = "Owned LaTeX source";
    let paper_hash = &direction_read_candidates(direction)[0].0;
    let original = b"\\documentclass{article}\n% Owner-edited source\n";
    seed(
        "research.workspace.put",
        json!({
            "user_id":1,"paper_hash":paper_hash,"lang":"en","expected_revision":0,"updated_at":1000,
            "workspace":{"hypothesis":"Owned basis","source_files":[{
                "path":"main.tex","content":std::str::from_utf8(original).unwrap(),"updated_at":11
            }]},
        }),
        "owner-edited-main",
    );
    let server = start_server_at_connection(root, connection, |_, _| {});
    let suffix = "?direction=Owned%20LaTeX%20source";
    let workspace = || {
        json_response(
            &request(
                server.address,
                "GET",
                &format!("/api/v4/research/workspace{suffix}"),
            ),
            200,
        )["data"]["workspace"]
            .clone()
    };
    let scaffold = |direction: &str, revision: u64, draft: Value| {
        request_with_body(server.address, "POST", "/api/v4/research/manuscript/scaffold", None,
            &json!({"direction":direction,"lang":"en","expected_revision":revision,"workspace":draft}).to_string())
    };
    let prior = workspace();
    assert_eq!(prior["revision"], 1);
    let mut left = prior.clone();
    left["manuscript"]["abstract"] = json!("Left & evidence");
    let mut right = prior.clone();
    right["manuscript"]["abstract"] = json!("Right & evidence");
    let (left, right) = thread::scope(|scope| {
        let first = scope.spawn(|| scaffold(direction, 1, left));
        let second = scope.spawn(|| scaffold(direction, 1, right));
        (first.join().unwrap(), second.join().unwrap())
    });
    let (winner, loser) = if left.starts_with("HTTP/1.1 200 ") {
        (left, right)
    } else {
        (right, left)
    };
    let winner = json_response(&winner, 200);
    let loser = json_response(&loser, 409);
    assert_eq!(loser["code"], "research_workspace_stale");
    let committed = &winner["data"]["workspace"];
    assert_eq!(committed["revision"], 2);
    assert_eq!(committed["stage"], "writing");
    assert_eq!(committed["hypothesis"], "Owned basis");
    assert_eq!(&workspace(), committed);
    let files = committed["source_files"].as_array().unwrap();
    let source_entries: BTreeMap<String, Vec<u8>> = files
        .iter()
        .map(|file| {
            (
                file["path"].as_str().unwrap().to_owned(),
                file["content"].as_str().unwrap().as_bytes().to_vec(),
            )
        })
        .collect();
    assert_eq!(source_entries["main.tex"], original);
    let abstract_body = committed["manuscript"]["abstract"]
        .as_str()
        .unwrap()
        .replace('&', r"\&");
    assert!(
        std::str::from_utf8(&source_entries["sections/abstract.tex"])
            .unwrap()
            .contains(&abstract_body)
    );

    let export = format!("/api/v4/research/manuscript/source.zip{suffix}");
    let response = request_with_body_bytes(server.address, "GET", &export, None, "");
    assert!(
        response.starts_with(b"HTTP/1.1 200 "),
        "{}",
        String::from_utf8_lossy(&response)
    );
    let boundary = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap();
    assert!(String::from_utf8_lossy(&response[..boundary])
        .to_ascii_lowercase()
        .contains("content-type: application/zip"));
    assert_eq!(
        stored_zip_entries(&response[boundary + 4..]),
        source_entries
    );

    json_response(
        &scaffold(
            direction,
            2,
            json!({"source_files":[{"path":"../outside.tex","content":"intrusion"}]}),
        ),
        400,
    );
    json_response(
        &scaffold(
            direction,
            2,
            json!({"runs":[{"id":"forged","execution_status":"completed"}]}),
        ),
        400,
    );
    assert_eq!(&workspace(), committed);

    let repeated = json_response(
        &scaffold(
            direction,
            2,
            json!({"manuscript":{"abstract":"Edited summary"}}),
        ),
        200,
    );
    assert_eq!(repeated["data"]["workspace"]["revision"], 3);
    assert_eq!(
        repeated["data"]["workspace"]["source_files"],
        committed["source_files"]
    );
    let altered = "Legacy source path";
    let altered_hash = &direction_read_candidates(altered)[0].0;
    seed(
        "research.workspace.put",
        json!({
            "user_id":1,"paper_hash":altered_hash,"lang":"en",
            "expected_revision":0,"updated_at":1000,
            "workspace":{"source_files":[{"path":"parts/../main.tex","content":"Owner bytes"}]},
        }),
        "legacy-source-path-alias",
    );
    let protected = json_response(&scaffold(altered, 1, json!({})), 501);
    assert_eq!(protected["code"], "research_workspace_workflow_required");

    let conflicting = "Colliding source tree";
    let conflicting_hash = &direction_read_candidates(conflicting)[0].0;
    seed(
        "research.workspace.put",
        json!({
            "user_id":1,"paper_hash":conflicting_hash,"lang":"en",
            "expected_revision":0,"updated_at":1000,
            "workspace":{"source_files":[{"path":"figures","content":"Existing text"}]},
        }),
        "owner-file-directory-collision",
    );
    json_response(&scaffold(conflicting, 1, json!({})), 400);
    let unchanged = json_response(
        &request(
            server.address,
            "GET",
            "/api/v4/research/workspace?direction=Colliding%20source%20tree",
        ),
        200,
    );
    let unchanged = &unchanged["data"]["workspace"];
    assert_eq!(unchanged["revision"], 1);
    assert_eq!(unchanged["source_files"].as_array().unwrap().len(), 1);
    assert_eq!(unchanged["source_files"][0]["content"], "Existing text");

    let empty = json_response(
        &scaffold(
            "New source tree",
            0,
            json!({"manuscript":{"title":"New draft"}}),
        ),
        200,
    );
    assert_eq!(empty["data"]["workspace"]["revision"], 1);
    assert!(empty["data"]["workspace"]["source_files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["path"] == "main.tex"));
}

/// The public exporter uses standard stored ZIP entries.
pub(super) fn stored_zip_entries(mut archive: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut entries = BTreeMap::new();
    while archive.starts_with(b"PK\x03\x04") {
        assert_eq!(u16::from_le_bytes(archive[8..10].try_into().unwrap()), 0);
        let size = u32::from_le_bytes(archive[18..22].try_into().unwrap()) as usize;
        let name_len = u16::from_le_bytes(archive[26..28].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(archive[28..30].try_into().unwrap()) as usize;
        let name = std::str::from_utf8(&archive[30..30 + name_len]).unwrap();
        let start = 30 + name_len + extra_len;
        assert!(entries
            .insert(name.to_owned(), archive[start..start + size].to_vec())
            .is_none());
        archive = &archive[start + size..];
    }
    assert!(archive.starts_with(b"PK\x01\x02"));
    entries
}
