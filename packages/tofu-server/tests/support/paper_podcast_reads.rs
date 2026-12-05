//! Public Podcast tab reads backed by saved reports and media in both authorities.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const STATUS: &str = "/api/v4/paper/podcast/status";
const LOOKUP: &str = "/api/v4/paper/podcast/lookup";
const SCRIPT: &str = "/api/v4/paper/podcast/script";
const HASH: &str = "a6a479b3e9996f994de914cab7dd817d";
const FOREIGN_HASH: &str = "b6a479b3e9996f994de914cab7dd817d";
const TAMPERED_HASH: &str = "c6a479b3e9996f994de914cab7dd817d";
const VOICE: &str = "cedar custom";
const REPORT_ONLY_HASH: &str = "d6a479b3e9996f994de914cab7dd817d";
const WAV: &[u8] = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\x20\x00\x10\x00";

#[test]
fn podcast_reads_saved_audio_through_sqlite() {
    let root = scratch("paper-podcast-sqlite");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    check(
        root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |operation, payload, id| {
            sql.seed(operation, payload, id);
        },
    );
}

#[test]
fn podcast_reads_saved_audio_through_tofu_db() {
    let root = scratch("paper-podcast-tofudb");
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
    check(
        root,
        json!({"host":"127.0.0.1","port":owner.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |operation, payload, id| {
            let owner = payload
                .get("user_id")
                .or_else(|| payload.get("owner_user_id"))
                .and_then(Value::as_u64)
                .unwrap();
            clients[owner as usize - 1]
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap();
        },
    );
}

pub(super) fn routing(provider: SocketAddr, voice_capability: bool, revision: u64) -> Value {
    let capability = if voice_capability { "tts" } else { "text" };
    let model = json!({"creator_id":"local","model_id":"fixture-voice"});
    json!({
        "owner_user_id":1,"tenant_id":"","expected_revision":revision-1,"updated_at":11.0,
        "document":{
            "contract_version":"tofu.model-routing/v2","revision":revision,
            "creators":[{"creator_id":"local","name":"Local"}],
            "models":[{"creator_id":"local","model_id":"fixture-voice","display_name":"Voice fixture",
                "capabilities":[capability],"context_window":8192}],
            "providers":[{"provider_id":"fixture","name":"Local fixture","scope":"local"}],
            "provider_accesses":[{"provider_access_id":"fixture","provider_id":"fixture","enabled":true,"quota_policy":{}}],
            "connections":[{"connection_id":"fixture","provider_access_id":"fixture","base_url":format!("http://{provider}"),
                "protocol":"openai","priority":1,"enabled":true}],
            "credentials":[{"credential_id":"fixture","provider_access_id":"fixture","kind":"local_identity",
                "enabled":true,"secret_reference":"","authorization":{"connection_ids":["fixture"],"models":[model]},"quota_policy":{}}],
            "offerings":[{"offering_id":"fixture","provider_access_id":"fixture","identity_state":"confirmed","model":model,
                "capabilities":[capability],"context_window":8192,"enabled":true,"stale":false,"priority":1}],
            "deployments":[{"deployment_id":"fixture","offering_id":"fixture","connection_id":"fixture",
                "wire_model_id":"fixture-voice-wire","priority":1,"max_output_tokens":256,
                "identity_confidence":"high","probe_status":"passed"}],
            "revocation_history":[],
        },
    })
}

fn podcast(owner: i64, hash: &str, mode: &str, status: &str, file: &Path) -> Value {
    json!({
        "user_id":owner,"paper_hash":hash,"mode":mode,"lang":"en","voice":VOICE,"status":status,
        "script":{"segments":[{"text":"Saved local transcript"}]},"meta":{"title":"A saved podcast"},
        "file_path":file,"duration_sec":3.5,"tts_model":"fixture-voice",
        "model":"fixture-writer","created_at":10,"updated_at":11,
    })
}

fn check(root: PathBuf, connection: Value, mut seed: impl FnMut(&str, Value, &str)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let provider = listener.local_addr().unwrap();
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("tts.json"),
        json!({"default_voice":format!(" {VOICE} ")}).to_string(),
    )
    .unwrap();

    let prefix = root.join("uploads/papers/podcast");
    let owned = prefix.join("1").join(HASH);
    let foreign = prefix.join("2").join(FOREIGN_HASH);
    let impostor = prefix.join("2").join(TAMPERED_HASH);
    for dir in [&owned, &foreign, &impostor] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("clip.wav"), WAV).unwrap();
    }
    let tampered = prefix.join("1").join(TAMPERED_HASH);
    #[cfg(unix)]
    std::os::unix::fs::symlink(impostor, &tampered).unwrap();

    seed(
        "paper.podcast.upsert",
        podcast(1, HASH, "short", "done", &owned.join("clip.wav")),
        "own-audio",
    );
    seed(
        "paper.podcast.upsert",
        podcast(2, FOREIGN_HASH, "short", "done", &foreign.join("clip.wav")),
        "other-audio",
    );
    seed(
        "paper.podcast.upsert",
        podcast(1, HASH, "full", "script_only", Path::new("")),
        "own-transcript",
    );
    seed(
        "paper.podcast.upsert",
        podcast(
            1,
            TAMPERED_HASH,
            "short",
            "done",
            &tampered.join("clip.wav"),
        ),
        "invalid-asset",
    );
    seed(
        "paper.report.upsert",
        json!({
            "user_id":1,"paper_hash":REPORT_ONLY_HASH,"lang":"en","report":"# Owned report",
            "meta":{},"created_at":10,
        }),
        "report-only",
    );
    seed(
        "paper.podcast.upsert",
        podcast(1, REPORT_ONLY_HASH, "full", "interrupted", Path::new("")),
        "interrupted-run",
    );
    seed(
        "model_routing.commit",
        routing(provider, false, 1),
        "text-only-provider",
    );

    let server = start_server_at_connection(root, connection, |_, _| {});
    let status = || json_response(&get(server.address, STATUS), 200)["data"].clone();
    let no_voice_route = status();
    assert_eq!(no_voice_route["tts_available"], false);
    assert_eq!(no_voice_route["models"], json!([]));
    seed(
        "model_routing.commit",
        routing(provider, true, 2),
        "tts-provider",
    );
    let available = status();
    assert_eq!(available["tts_available"], true);
    assert_eq!(available["default_voice"], VOICE);
    assert_eq!(
        available["models"],
        json!([{"model":"fixture-voice","provider_id":"fixture"}])
    );

    let lookup = |hash, mode| {
        let response = request_with_body(
            server.address,
            "POST",
            LOOKUP,
            None,
            &json!({"paper_hash":hash,"mode":mode,"lang":"en"}).to_string(),
        );
        json_response(&response, 200)["data"].clone()
    };
    let data = lookup(HASH, "short");
    assert_eq!(data["cached"], true);
    assert_eq!(
        data["script"]["segments"][0]["text"],
        "Saved local transcript"
    );
    assert_eq!(data["model"], "fixture-writer");
    assert_eq!(data["durationSec"], 3.5);
    let audio = format!("/api/v4/paper/podcast/audio/{HASH}/short/en/cedar%20custom");
    assert_eq!(data["audioUrl"], audio);
    let transcript = json_response(
        &get(
            server.address,
            &format!("{SCRIPT}?paper_hash={HASH}&mode=short&lang=en"),
        ),
        200,
    );
    assert_eq!(transcript["data"]["script"], data["script"]);
    assert_eq!(transcript["data"]["audioUrl"], audio);
    assert_eq!(lookup(HASH, "full")["scriptOnly"], true);
    assert_eq!(lookup(FOREIGN_HASH, "short")["found"], false);
    assert_eq!(
        lookup(REPORT_ONLY_HASH, "short"),
        json!({"found":false,"tts_available":true,"report_available":true}),
    );
    assert_eq!(
        lookup(REPORT_ONLY_HASH, "full"),
        json!({"found":true,"interrupted":true,"report_available":true}),
    );
    assert_eq!(lookup(TAMPERED_HASH, "short")["audioUrl"], "");
    json_response(
        &get(
            server.address,
            &format!("/api/v4/paper/podcast/audio/{TAMPERED_HASH}/short/en/cedar%20custom"),
        ),
        404,
    );
    json_response(
        &get(
            server.address,
            &format!("/api/v4/paper/podcast/audio/{FOREIGN_HASH}/short/en/cedar%20custom"),
        ),
        404,
    );

    let mut socket = TcpStream::connect(server.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        socket,
        "GET {audio} HTTP/1.1\r\nHost: test\r\nRange: bytes=44-47\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).unwrap();
    let headers = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    assert!(
        response.starts_with(b"HTTP/1.1 206 "),
        "{}",
        String::from_utf8_lossy(&response)
    );
    assert!(String::from_utf8_lossy(&response[..headers])
        .to_ascii_lowercase()
        .contains("content-type: audio/wav"));
    assert_eq!(&response[headers + 4..], &WAV[44..48]);
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}
