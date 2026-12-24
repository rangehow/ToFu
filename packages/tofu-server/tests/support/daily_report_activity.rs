//! Real owner-scoped conversation activity through daily report HTTP routes.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const DAY_3_NOON: u64 = 1_738_584_000_000;
const DAY_4_MIDNIGHT: u64 = 1_738_627_200_000;

#[test]
fn daily_activity_from_sqlite() {
    let root = scratch("daily-activity-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|op, body, id| sidecar.seed(op, body, id));
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    verify_activity(root, owner, foreign);
}

#[test]
fn daily_activity_from_tofu_db() {
    let root = scratch("daily-activity-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let foreign = authority_with_owner(Some(database), 2);
    let owner_config =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    let foreign_config =
        json!({"host":"127.0.0.1","port":foreign.port,"token":TOKEN,"ownerId":2,"tenantId":1});
    let other = fixture_client(&root, 2, &foreign_config);
    seed_other(|op, body, id| other.command(op, body.as_object(), Some(id), None).unwrap());
    verify_activity(root, owner_config, foreign_config);
}

fn fixture_client(root: &Path, owner: u64, connection: &Value) -> StorageV2Client {
    let connection_file = root.join(format!("activity-{owner}.json"));
    std::fs::write(&connection_file, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&connection_file).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    client
}

fn seed_turns(client: &StorageV2Client, owner: u64, conv: &str, timestamps: &[u64]) {
    let created = client
        .command(
            "conversation.create",
            json!({"user_id":owner,"conv_id":conv,"created_at":timestamps[0]}).as_object(),
            Some(conv),
            None,
        )
        .unwrap();
    assert_eq!(created["applied"], true);
    for (ordinal, timestamp) in timestamps.iter().enumerate() {
        let turn = format!("{conv}-turn-{ordinal}");
        let result = client.command(
            "turn.append_settled",
            json!({
                "user_id":owner,"conversation_id":conv,"command_id":turn,"turn_id":turn,
                "actor":"human","projection":{"content":"Persisted activity","timestamp":timestamp},
            }).as_object(),
            Some(&turn),
            None,
        ).unwrap();
        assert_eq!(result["turn"]["turnId"], turn, "{result}");
    }
}

fn verify_activity(root: PathBuf, owner: Value, foreign: Value) {
    let owner_storage = fixture_client(&root, 1, &owner);
    let foreign_storage = fixture_client(&root, 2, &foreign);
    seed_turns(
        &owner_storage,
        1,
        "owner-spanning-days",
        &[DAY_3_NOON, DAY_3_NOON + 1, DAY_4_MIDNIGHT],
    );
    seed_turns(&owner_storage, 1, "owner-only-day-three", &[DAY_3_NOON + 2]);
    seed_turns(
        &foreign_storage,
        2,
        "foreign-only-day-three",
        &[DAY_3_NOON + 3],
    );

    let server = start_server_at_connection(root, owner, |_, cmd| {
        cmd.env("TZ", "UTC");
    });
    let other = start_server_at_connection(
        scratch(&format!("{}-other-activity", server.address.port())),
        foreign,
        |_, cmd| {
            cmd.env("TZ", "UTC")
                .env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let verify_day = |address, token, day, expected| {
        let date = format!("2025-02-{day:02}");
        let response = request_with_token(
            address,
            "GET",
            &format!("/api/v4/daily-report/conv-count/{date}"),
            token,
        );
        assert_eq!(
            json_response(&response, 200)["data"],
            json!({"date":date,"count":expected})
        );
    };
    verify_day(server.address, None, 3, 2);
    verify_day(server.address, None, 4, 1);
    verify_day(server.address, None, 5, 0);
    verify_day(other.address, Some(OTHER_KEY), 3, 1);
    verify_day(other.address, Some(OTHER_KEY), 4, 0);

    let calendar = "/api/v4/daily-report/calendar/2025/2";
    assert_eq!(
        json_response(&get(server.address, calendar), 200)["data"]["conv_days"],
        json!({"3":2,"4":1})
    );
    let foreign_calendar = request_with_token(other.address, "GET", calendar, Some(OTHER_KEY));
    assert_eq!(
        json_response(&foreign_calendar, 200)["data"]["conv_days"],
        json!({"3":1})
    );
}
