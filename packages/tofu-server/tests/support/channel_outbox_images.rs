//! Serve an already queued original image from its immutable published artifact.

use super::{knowledge_batch_upload::json_response, *};
use base64::{engine::general_purpose::STANDARD, Engine};

const OUTBOX: &str = "ob1234567890abcdef1234567890abcdef";
const OTHER_OUTBOX: &str = "obfedcba0987654321fedcba0987654321";
const CONVERSATION: &str = "channel-image-attachment-conversation";
const ARTIFACT: &str = "channel-published-original-image";
const CORRUPT_ARTIFACT: &str = "channel-corrupt-original-image";
const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNYuOkwAAQOAhfr5VroAAAAAElFTkSuQmCC";
const PNG_SHA: &str = "e5dc9c0a3298e2b077ec4a3b3155713a0af20d362c890fd40d80ea75995816de";
const INVALID_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR412P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";
const INVALID_PNG_SHA: &str = "4baa48551652c78c81ac1ef6da7850670b04d5bf506d8ac2cba0fbffedebeb59";
const ANIMATED: [(&str, &str, &str); 3] = [
    (
        "channel-two-frame-image",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACGFjVEwAAAACAAAAAPONk3AAAAAaZmNUTAAAAAAAAAABAAAAAQAAAAAAAAAAAAEACgAAWn8w0AAAAAxJREFUeJxj+M/AAAADAQEAyf6S7wAAABpmY1RMAAAAAQAAAAEAAAABAAAAAAAAAAAAAQAKAADBDNoEAAAAEGZkQVQAAAACeJxjYGD4DwABAwEAaL/t9AAAAABJRU5ErkJggg==",
        "f8ed59b5aa6a3c2b2f3a257cff6f022e67e582a399e04be18e7b8f9a1b45b020",
    ),
    (
        "channel-image-with-poster",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACGFjVEwAAAABAAAAALQt6aAAAAAMSURBVHicY/jPwAAAAwEBAMn+ku8AAAAaZmNUTAAAAAAAAAABAAAAAQAAAAAAAAAAAAEACgAAWn8w0AAAABBmZEFUAAAAAXicY2Bg+A8AAQMBANV1gToAAAAASUVORK5CYII=",
        "843439f14410fd18d47067eb2eea7d9fa098d64279c92f6ce020047c702a5759",
    ),
    (
        // Frame two has an invalid scanline filter, despite valid CRCs and artifact digests.
        "channel-image-with-invalid-second-frame",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACGFjVEwAAAACAAAAAPONk3AAAAAaZmNUTAAAAAAAAAABAAAAAQAAAAAAAAAAAAEACgAAWn8w0AAAAAxJREFUeJxj+M/AAAADAQEAyf6S7wAAABpmY1RMAAAAAQAAAAEAAAABAAAAAAAAAAAAAQAKAADBDNoEAAAAEGZkQVQAAAACeJxjZWD4DwABFwEFSW1XmAAAAABJRU5ErkJggg==",
        "94476733e9fe1d76eae913a2c88d4e834c28f13f0bda71ba3ec146447010d470",
    ),
];

#[test]
fn sqlite_channel_downloads_a_published_outbox_image() {
    let root = scratch("sqlite-outbox-published-image");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("record.put", outbox(2, OTHER_OUTBOX), OTHER_OUTBOX);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify(root, connection, |op, payload, receipt| {
        sidecar.seed(op, payload, receipt)
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_a_published_outbox_image() {
    let root = scratch("tofudb-outbox-published-image");
    let config = |daemon: &RunningServer, owner| {
        json!({"host":"127.0.0.1",
        "port":daemon.address.port(),"token":TOKEN,"ownerId":owner,"tenantId":1})
    };
    {
        let foreign = start_native_authority_for_owner(&root, 2, false);
        let client = swarm_dispatch::connect_authority(&root, &config(&foreign, 2));
        client
            .command(
                "record.put",
                outbox(2, OTHER_OUTBOX).as_object(),
                Some(OTHER_OUTBOX),
                None,
            )
            .unwrap();
    }
    let daemon = serve_native_authority_for_owner(&root, 1, false);
    let connection = config(&daemon, 1);
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(root, connection, |op, payload, receipt| {
        client
            .command(op, payload.as_object(), Some(receipt), None)
            .unwrap()
    });
}

fn outbox(owner: u64, id: &str) -> Value {
    let original = json!({"name":"response.png","type":"image/png","size":69,"kind":"image",
        "sha256":PNG_SHA,"source":{"artifact":ARTIFACT,"store":"asset","conversationId":CONVERSATION}});
    let mut changed = original.clone();
    changed["sha256"] = json!("0".repeat(64));
    let mut other_conversation = original.clone();
    other_conversation["source"]["conversationId"] = json!("a-different-conversation");
    let mut corrupt = original.clone();
    corrupt["source"]["artifact"] = json!(CORRUPT_ARTIFACT);
    corrupt["sha256"] = json!(INVALID_PNG_SHA);
    let mut attachments = vec![original.clone(), changed, other_conversation, corrupt];
    for (artifact, data, digest) in ANIMATED {
        let mut record = original.clone();
        record["source"]["artifact"] = json!(artifact);
        record["sha256"] = json!(digest);
        record["size"] = json!(STANDARD.decode(data).unwrap().len());
        attachments.push(record);
    }
    json!({"namespace":"channels.v1","user_id":owner,"key":format!("u{owner}/outbox/{id}"),
        "expected_version":0,"value":{"id":id,"attachments":attachments}})
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    seed(
        "conversation.create",
        json!({"conv_id":CONVERSATION,"user_id":1}),
        CONVERSATION,
    );
    for (artifact, data, sha256) in [
        (ARTIFACT, PNG_BASE64, PNG_SHA),
        // Dimensions and both digests match this version. Its PNG data CRC is invalid.
        (CORRUPT_ARTIFACT, INVALID_PNG_BASE64, INVALID_PNG_SHA),
    ]
    .into_iter()
    .chain(ANIMATED)
    {
        let result = seed(
            "artifact.create",
            json!({
                "user_id":1,"artifact_id":artifact,"conv_id":CONVERSATION,"source":"response_asset",
                "format":"markdown","title":"Published original",
                "content":json!({"version":1,"data":data}).to_string(),
                "task_id":"historical-channel-image-publication","created_at":2500,
                "meta":{"responseAsset":{"version":1,"ownerUserId":1,"alt":"Published original",
                    "mime":"image/png","width":1,"height":1,
                    "sizeBytes":STANDARD.decode(data).unwrap().len(),"sha256":sha256}},
            }),
            artifact,
        );
        assert_eq!(result["artifact"]["id"], artifact);
    }
    seed("record.put", outbox(1, OUTBOX), OUTBOX);
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let attachment = |item, index| format!("/api/v4/channels/outbox/{item}/attachments/{index}");
    verify_image_bytes(server.address, &attachment(OUTBOX, 0), PNG_BASE64);

    let head = request(server.address, "HEAD", &attachment(OUTBOX, 0));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head.to_ascii_lowercase().contains("content-length: 69"));
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
    let changed = json_response(&get(server.address, &attachment(OUTBOX, 1)), 409);
    assert_eq!(changed["code"], "attachment_changed");
    let mismatched = json_response(&get(server.address, &attachment(OUTBOX, 2)), 409);
    assert_eq!(mismatched["code"], "attachment_not_found");
    let corrupt = json_response(&get(server.address, &attachment(OUTBOX, 3)), 409);
    assert_eq!(corrupt["code"], "attachment_not_found");
    let foreign = json_response(&get(server.address, &attachment(OTHER_OUTBOX, 0)), 404);
    assert_eq!(foreign["code"], "not_found");

    verify_image_bytes(server.address, &attachment(OUTBOX, 4), ANIMATED[0].1);
    verify_image_bytes(server.address, &attachment(OUTBOX, 5), ANIMATED[1].1);
    let invalid_frame = json_response(&get(server.address, &attachment(OUTBOX, 6)), 409);
    assert_eq!(invalid_frame["code"], "attachment_not_found");
}

fn verify_image_bytes(address: SocketAddr, path: &str, encoded: &str) {
    let expected = STANDARD.decode(encoded).unwrap();
    let response = request_with_body_bytes(address, "GET", path, None, "");
    let split = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split])
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        headers.starts_with("http/1.1 200 "),
        "{path}: {}",
        String::from_utf8_lossy(&response)
    );
    assert!(headers.contains("content-type: image/png"));
    assert!(headers.contains(&format!("content-length: {}", expected.len())));
    assert!(headers.contains("cache-control: private, no-store"));
    assert!(headers.contains("x-content-type-options: nosniff"));
    assert_eq!(&response[split + 4..], expected);
}
