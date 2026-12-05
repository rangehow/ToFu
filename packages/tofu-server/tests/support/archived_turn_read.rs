//! Settled Turn reads exercise the same legacy projection as the sync snapshot.
use super::{knowledge_batch_upload::json_response, *};

#[test]
fn sqlite_archived_turn_reads_a_saved_activity_timeline() {
    verify_activity_timeline(true, false);
}

#[test]
fn tofudb_archived_turn_reads_a_saved_activity_timeline() {
    verify_activity_timeline(false, false);
}

#[test]
fn sqlite_archived_turn_reassembles_a_missing_tool_segment() {
    verify_activity_timeline(true, true);
}

#[test]
fn tofudb_archived_turn_reassembles_a_missing_tool_segment() {
    verify_activity_timeline(false, true);
}

fn verify_activity_timeline(sqlite: bool, needs_assembly: bool) {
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
    let mut archived = json!({
        "content":"Archived answer",
        "segments":[{"type":"text","text":"Archived answer","blockId":"text:terminal",
            "terminal":true,"deliverable":true}],
        "activityTimeline":{"blockId":"activity-timeline","version":1,"entries":[
            {"id":"model-end","spanId":"model","seq":1,"occurredAt":1700000000000_i64,
             "kind":"model","status":"succeeded","severity":"info","count":1}]},
    });
    if needs_assembly {
        archived["segments"] = json!([{"type":"system_note","noteKind":"system-intervention",
            "blockId":"historical-note","text":"A preserved note","action":"continue"}]);
        archived["toolRounds"] = json!([{"toolName":"read_files","toolCallId":"archived-read",
            "status":"done","llmRound":1,"toolContent":"Saved tool result",
            "assistantContent":"Before the saved tool"}]);
    }
    let saved = seed(
        "turn.append_settled",
        json!({
            "user_id":1,"conversation_id":"archived-source","command_id":"archive-turn",
            "turn_id":"archived-timeline","actor":"assistant","kind":"reply",
            "projection":archived,
        }),
        "archive-turn",
    );
    assert_eq!(
        saved["turn"]["projection"]["activityTimeline"]["entries"][0]["id"],
        "model-end"
    );
    if needs_assembly {
        assert_eq!(
            saved["turn"]["projection"]["segments"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            saved["turn"]["projection"]["segments"][0]["blockId"],
            "historical-note"
        );
    }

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
    assert_eq!(
        projection["activityTimeline"]["blockId"],
        "activity-timeline"
    );
    let segments = projection["segments"].as_array().unwrap();
    let terminal = segments.last().unwrap();
    assert_eq!(terminal["text"], "Archived answer");
    assert_eq!(terminal["blockId"], "text:terminal");
    if needs_assembly {
        assert_eq!(segments.len(), 4);
        assert_eq!(segments[0]["text"], "Before the saved tool");
        assert_eq!(segments[1]["id"], "archived-read");
        assert_eq!(segments[1]["result"]["content"], "Saved tool result");
        assert_eq!(segments[2]["blockId"], "historical-note");
        assert_eq!(segments[2]["text"], "A preserved note");
        assert_eq!(segments[2]["action"], "continue");
        let mut seen = std::collections::BTreeSet::new();
        for segment in segments {
            assert!(segment.get("_sourceRoundIdx").is_none());
            let id = segment["blockId"].as_str().unwrap();
            assert_ne!(id, "activity-timeline");
            assert!(seen.insert(id), "repeated stable block ID: {id}");
        }
    }
}
