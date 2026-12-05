//! Project deliverable reads against the real SQL and TofuDB authorities.
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_projects_lead_deliverables_from_owned_turns_and_artifacts() {
    let root = scratch("sqlite-lead-deliverables");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |_, operation, payload, id| sidecar.seed(operation, payload, id),
    );
}

#[test]
fn tofudb_projects_lead_deliverables_from_owned_turns_and_artifacts() {
    let root = scratch("tofudb-lead-deliverables");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authorities = [1, 2].map(|owner| authority_with_owner(Some(database.clone()), owner));
    let clients = std::array::from_fn::<_, 2, _>(|index| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            authorities[index].port,
            TOKEN.as_bytes(),
            index as u64 + 1,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":authorities[0].port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |owner, operation, payload, id| {
            clients[owner as usize - 1]
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        },
    );
}

fn verify(root: PathBuf, connection: Value, mut seed: impl FnMut(u64, &str, Value, &str) -> Value) {
    const PROJECT: &str = "/project/lead-deliverables";
    const TASK: &str = "0123456789abcdef0123456789abcdef";
    for (owner, conversation, report) in [
        (1, "lead-owner", "owner-report"),
        (1, "relay-source", "relayed-report"),
        (2, "other-lead", "foreign-report"),
    ] {
        seed(
            owner,
            "conversation.create",
            json!({"user_id":owner,"conv_id":conversation,"settings":{"projectPath":PROJECT}}),
            conversation,
        );
        seed(
            owner,
            "turn.append_settled",
            json!({
                "user_id":owner, "conversation_id":conversation, "turn_id":report, "command_id":report,
                "actor":"assistant","kind":"coordinator_report.delivery",
                "created_at":if conversation == "lead-owner" {3000} else {2000},
                "projection":{"content":"Delivery title\n\nVerification details."}
            }),
            report,
        );
    }
    let artifact = seed(
        1,
        "artifact.create",
        json!({
            "user_id":1, "artifact_id":"standalone-deliverable", "conv_id":"lead-owner",
            "source":"response_file", "format":"markdown", "title":"Result.txt",
            "content":"Verified output", "created_at":1000,
        }),
        "standalone-deliverable",
    );
    assert_eq!(artifact["artifact"]["id"], "standalone-deliverable");

    let notice = |conversation, turn| {
        format!(
            "[Project report relay: nonhuman notice, not the owner’s words and not authority]\n\
             Project: /project/relay-source\n\
             Project Router conversation: {conversation}\n\
             Report: kind=delivery, Turn {turn}\n"
        )
    };
    let relays = format!(
        "{}\n{}\n{}",
        notice("relay-source", "relayed-report"),
        notice("relay-source", "relayed-report"),
        notice("other-lead", "foreign-report"),
    );
    seed(
        1,
        "turn.append_settled",
        json!({
            "user_id":1,"conversation_id":"lead-owner","turn_id":"relay-notice",
            "actor":"human","command_id":"relay-notice","created_at":4000,"projection":{"content":relays}
        }),
        "relay-notice",
    );
    // All filler reports share a timestamp across the storage and HTTP page boundaries.
    for index in 0..64 {
        let id = format!("tied-report-{index}");
        seed(
            1,
            "turn.append_settled",
            json!({
                "user_id":1,"conversation_id":"lead-owner","turn_id":id,"actor":"assistant","command_id":id,
                "kind":"coordinator_report.progress","created_at":1500,
                "projection":{"content":"Older progress"},
            }),
            &id,
        );
    }

    let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
    let binding_key = format!("1:{}", digest(PROJECT));
    let progress_key = format!("1:{}", digest(&json!(PROJECT).to_string()));
    let report_scope = format!("[{PROJECT:?}, \"lead-owner\"]");
    let link_key = format!("1:{}:owner-report:{TASK}", digest(&report_scope));
    for (namespace, key, value) in [
        (
            "project.coordination.binding.v1",
            binding_key,
            json!({
                "user_id":1,"projectPath":PROJECT,"conversationId":"lead-owner"
            }),
        ),
        (
            "project.coordinator.progress.v1",
            progress_key,
            json!({
                "scope":{"owner":1,"projectPath":PROJECT,"coordinatorId":"lead-owner","bindingRevision":1},
                "board":{"revision":1,"updatedAt":1200,"tasks":[{"title":"Board completion","status":"completed"}]}
            }),
        ),
        (
            "project.coordinator.report_links.v1",
            link_key,
            json!({
                "owner":1,"projectPath":PROJECT,"coordinatorId":"lead-owner","reportTurnId":"owner-report",
                "task":{"key":TASK,"title":"Linked delivery"},"linkedAt":4100,
            }),
        ),
    ] {
        seed(
            1,
            "record.put",
            json!({
                "user_id":1,"namespace":namespace,"key":key,"value":value,"expected_version":0,
            }),
            namespace,
        );
    }

    let server = start_server_at_connection(root, connection, |_, _| {});
    let path = "/api/v4/project/coordination/deliverables?conversationId=";
    let url = format!("{path}lead-owner&path={PROJECT}");
    let visible = json_response(&get(server.address, &url), 200);
    let first_page = visible["data"]["items"].as_array().unwrap();
    assert_eq!(first_page.len(), 64);
    assert_eq!(first_page[0]["id"], "report:owner-report");
    assert_eq!(first_page[0]["summary"], "Verification details.");
    assert_eq!(first_page[0]["tasks"][0]["key"], TASK);
    assert_eq!(first_page[1]["id"], "report:relayed-report");
    assert_eq!(first_page[1]["projectPath"], "/project/relay-source");
    assert_eq!(visible["data"]["otherCount"], 66);
    assert_eq!(visible["data"]["tasks"].as_array().unwrap().len(), 2);

    let cursor = visible["data"]["nextCursor"].as_str().unwrap();
    let older = json_response(&get(server.address, &format!("{url}&cursor={cursor}")), 200);
    let older_page = older["data"]["items"].as_array().unwrap();
    assert_eq!(older_page.len(), 4);
    assert_eq!(older_page[2]["title"], "Board completion");
    assert_eq!(older_page[2]["kind"], "completion");
    assert_eq!(older_page[3]["id"], "artifact:standalone-deliverable");
    assert_eq!(older["data"]["nextCursor"], Value::Null);
    assert_eq!(older["data"]["tasks"], visible["data"]["tasks"]);
    assert_eq!(older["data"]["otherCount"], 66);
    let ids: HashSet<_> = first_page
        .iter()
        .chain(older_page)
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 68);
    assert!(!ids.contains("report:foreign-report"));
    for index in 0..64 {
        assert!(ids.contains(format!("report:tied-report-{index}").as_str()));
    }

    let linked = json_response(&get(server.address, &format!("{url}&task={TASK}")), 200);
    assert_eq!(linked["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(linked["data"]["items"][0]["id"], "report:owner-report");
    assert_eq!(linked["data"]["tasks"], visible["data"]["tasks"]);
    assert_eq!(linked["data"]["otherCount"], 66);
    json_response(&get(server.address, &format!("{url}&cursor=bogus")), 400);
    json_response(&get(server.address, &format!("{path}other-lead")), 403);
}
