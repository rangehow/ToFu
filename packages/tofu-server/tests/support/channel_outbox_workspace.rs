//! Read previously queued originals through an owner's live registered folders.

use super::{knowledge_batch_upload::json_response, *};
use sha2::{Digest, Sha256};

const OUTBOX: &str = "ob2314567890abcdef1234567890abcdef";
const IMAGE: &[u8] = include_bytes!("../fixtures/channel-baseline.jpg");

#[cfg(unix)]
#[test]
fn sqlite_channel_downloads_a_registered_workspace_original() {
    let root = scratch("sqlite-registered-outbox-original");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify(root, connection, |payload| {
        sidecar.seed("record.put", payload, OUTBOX);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_a_registered_workspace_original() {
    let root = scratch("tofudb-registered-outbox-original");
    let daemon = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":daemon.address.port(),
        "token":TOKEN,"ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(root, connection, |payload| {
        client
            .command("record.put", payload.as_object(), Some(OUTBOX), None)
            .unwrap();
    });
}

#[cfg(unix)]
fn verify(root: PathBuf, connection: Value, seed: impl Fn(Value)) {
    let primary = root.join("projects/primary");
    let registered = root.join("projects/secondary");
    let foreign = root.join("projects/other-owner");
    let folder_config = root.join("data/config/folders.json");
    std::fs::create_dir_all(folder_config.parent().unwrap()).unwrap();
    let write_registration = |include_secondary: bool| {
        let mut paths = vec![&primary];
        if include_secondary {
            paths.push(&registered);
        }
        std::fs::write(
            &folder_config,
            json!([
                {"id":"personal-projects","ownerUserId":1,"projectPaths":paths},
                {"id":"foreign-projects","ownerUserId":2,"projectPaths":[foreign]},
            ])
            .to_string(),
        )
        .unwrap();
    };
    std::fs::create_dir_all(&primary).unwrap();
    write_registration(true);
    let workspace_image = |project: &Path| {
        let file = project.join("deliverables/report.jpg");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, IMAGE).unwrap();
        (
            file.clone(),
            json!({
                "name":"report.jpg","kind":"image","type":"image/jpeg","size":IMAGE.len(),
                "sha256":format!("{:x}", Sha256::digest(IMAGE)),"renditionOf":null,"state":"pending",
                "source":{"path":file,"roots":[project],"project":project},
            }),
        )
    };
    let (file, approved) = workspace_image(&registered);
    let (_, other_owner) = workspace_image(&foreign);
    let mut mismatched_snapshot = approved.clone();
    mismatched_snapshot["source"]["roots"] = json!([primary]);
    seed(
        json!({"namespace":"channels.v1","user_id":1,"key":format!("u1/outbox/{OUTBOX}"),
            "expected_version":0,
            "value":{"id":OUTBOX,"attachments":[approved,other_owner,mismatched_snapshot]},
        }),
    );
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let route = |index| format!("/api/v4/channels/outbox/{OUTBOX}/attachments/{index}");
    let response = request_with_body_bytes(server.address, "GET", &route(0), None, "");
    let split = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split])
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        headers.starts_with("http/1.1 200 "),
        "{}",
        String::from_utf8_lossy(&response)
    );
    assert!(headers.contains("content-type: image/jpeg"));
    assert!(headers.contains("cache-control: private, no-store"));
    assert_eq!(&response[split + 4..], IMAGE);
    let head = request(server.address, "HEAD", &route(0));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head
        .to_ascii_lowercase()
        .contains(&format!("content-length: {}", IMAGE.len())));
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");

    let foreign = json_response(&get(server.address, &route(1)), 409);
    assert_eq!(foreign["code"], "attachment_project_unknown");
    let mismatched = json_response(&get(server.address, &route(2)), 409);
    assert_eq!(mismatched["code"], "attachment_unavailable");
    std::fs::write(&file, vec![0; IMAGE.len()]).unwrap();
    let changed = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(changed["code"], "attachment_changed");

    std::fs::write(&file, IMAGE).unwrap();
    write_registration(false);
    let revoked = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(revoked["code"], "attachment_project_unknown");
}
