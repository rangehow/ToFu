//! Settled Turn reads exercise the same legacy projection as the sync snapshot.
use super::{knowledge_batch_upload::json_response, *};

#[test]
fn sqlite_archived_turn_reads_a_saved_activity_timeline() {
    verify_activity_timeline(true);
}

#[test]
fn tofudb_archived_turn_reads_a_saved_activity_timeline() {
    verify_activity_timeline(false);
}

fn verify_activity_timeline(sqlite: bool) {
    let root = scratch("archived-turn-with-timeline");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let port = match &sql {
        Some(sql) => sql.authority.port,
        None => native.as_ref().unwrap().address.port(),
    };
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    if sqlite {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["tenantId"] = json!(1);
    }
    let storage = swarm_dispatch::connect_authority(&root, &connection);
    let seed = |operation: &str, payload: Value, command: &str| {
        storage
            .command(operation, payload.as_object(), Some(command), None)
            .unwrap()
    };
    seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":"archived-source"}),
        "archive-conversation",
    );
    let saved = seed(
        "turn.append_settled",
        json!({
            "user_id":1,"conversation_id":"archived-source","command_id":"archive-turn",
            "turn_id":"archived-timeline","actor":"assistant","kind":"reply",
            "projection":{"content":"Archived answer","segments":[{"type":"text",
                "text":"Archived answer","blockId":"text:terminal","terminal":true,"deliverable":true}],
                "activityTimeline":{"blockId":"activity-timeline","version":1,"entries":[
                    {"id":"model-end","spanId":"model","seq":1,"occurredAt":1700000000000_i64,
                     "kind":"model","status":"succeeded","severity":"info","count":1}]}}
        }),
        "archive-turn",
    );
    assert_eq!(
        saved["turn"]["projection"]["activityTimeline"]["entries"][0]["id"],
        "model-end"
    );

    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let path = "/api/v4/conversations/archived-source/turns/archived-timeline";
    let reply = json_response(&get(server.address, path), 200);
    assert_eq!(reply["contract"], "tofu.conversation-sync.turn-read/v1");
    assert_eq!(
        reply["turn"]["projectionRevision"],
        saved["turn"]["projectionRevision"]
    );
    let projection = &reply["turn"]["projection"];
    assert_eq!(
        projection["activityTimeline"]["entries"][0]["id"],
        "model-end"
    );
    assert_eq!(projection["segments"][0]["text"], "Archived answer");
    assert_eq!(projection["segments"][0]["blockId"], "text:terminal");
}
