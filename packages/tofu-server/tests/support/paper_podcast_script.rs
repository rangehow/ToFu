//! Browser Podcast generation and cold recovery with an owned report and local model.
use super::knowledge_batch_upload::json_response;
use super::*;
use serde_json::Map;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const HASH: &str = "e6a479b3e9996f994de914cab7dd817d";
const FOREIGN: &str = "f6a479b3e9996f994de914cab7dd817d";
const SOURCE: &str = "The violet lattice was observed in 12 independent samples.";
const START: &str = "/api/v4/paper/podcast/start";
const LOOKUP: &str = "/api/v4/paper/podcast/lookup";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Publish,
    Stop,
    Audio,
    PricedAudio,
}

#[test]
fn paper_podcast_script_persists_through_sqlite() {
    check_sqlite(Case::Publish);
}

#[test]
fn paper_podcast_stop_cancels_owned_provider_through_sqlite() {
    check_sqlite(Case::Stop);
}

#[test]
fn paper_podcast_audio_persists_through_sqlite() {
    check_sqlite(Case::Audio);
}

#[test]
fn paper_podcast_refuses_media_priced_speech_through_sqlite() {
    check_sqlite(Case::PricedAudio);
}

fn check_sqlite(case: Case) {
    let root = scratch("paper-podcast-script-sqlite");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    check(
        case,
        root,
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        None,
        |operation, payload, id| {
            sql.seed(operation, payload, id);
        },
    );
}

#[test]
fn paper_podcast_script_persists_through_tofu_db() {
    check_tofu_db(Case::Publish);
}

#[test]
fn paper_podcast_stop_cancels_owned_provider_through_tofu_db() {
    check_tofu_db(Case::Stop);
}

#[test]
fn paper_podcast_audio_persists_through_tofu_db() {
    check_tofu_db(Case::Audio);
}

#[test]
fn paper_podcast_refuses_media_priced_speech_through_tofu_db() {
    check_tofu_db(Case::PricedAudio);
}

fn check_tofu_db(case: Case) {
    let root = scratch("paper-podcast-script-tofudb");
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
        case,
        root,
        json!({"host":"127.0.0.1","port":owner.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        Some(&owner),
        |operation, payload, id| {
            let owner = payload["user_id"]
                .as_u64()
                .or_else(|| payload["owner_user_id"].as_u64())
                .unwrap();
            clients[owner as usize - 1]
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap();
        },
    );
}

fn check(
    case: Case,
    root: PathBuf,
    connection: Value,
    authority: Option<&FakeAuthority>,
    mut seed: impl FnMut(&str, Value, &str),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut catalog = super::paper_podcast_reads::routing(listener.local_addr().unwrap(), false, 1);
    let offering = catalog["document"]["offerings"][0].as_object_mut().unwrap();
    // The explicit flat aliases also let the pre-migration handler reach this fixture.
    offering.extend(Map::from_iter([
        ("provider_id".into(), json!("fixture")),
        ("connection_id".into(), json!("fixture")),
        ("model_id".into(), json!("fixture-voice")),
        ("wire_model".into(), json!("fixture-voice-wire")),
        (
            "actual_pricing".into(),
            json!({"input":0,"output":0,"currency":"USD"}),
        ),
    ]));
    let mut speech_listener = matches!(case, Case::Audio | Case::PricedAudio)
        .then(|| TcpListener::bind("127.0.0.1:0").unwrap());
    if let Some(listener) = &speech_listener {
        let address = listener.local_addr().unwrap();
        let mut speech_catalog = json!({
            "models":[{"creator_id":"local","model_id":"fixture-speech","display_name":"Speech fixture","capabilities":["tts"],"context_window":8192}],
            "providers":[{"provider_id":"speech","name":"Local speech","scope":"local"}],
            "provider_accesses":[{"provider_access_id":"speech","provider_id":"speech","enabled":true,"quota_policy":{}}],
            "connections":[{"connection_id":"speech","provider_access_id":"speech","base_url":format!("http://{address}"),
                "protocol":"openai","priority":1,"enabled":true}],
            "credentials":[{"credential_id":"speech","provider_access_id":"speech","kind":"local_identity","enabled":true,
                "secret_reference":"","authorization":{"connection_ids":["speech"],"models":[{"creator_id":"local","model_id":"fixture-speech"}]},"quota_policy":{}}],
            "offerings":[{"offering_id":"speech","provider_access_id":"speech","identity_state":"confirmed",
                "model":{"creator_id":"local","model_id":"fixture-speech"},"capabilities":["tts"],
                "context_window":8192,"enabled":true,"stale":false,"priority":1,
                "actual_pricing":{"input":0,"output":0,"currency":"USD"}}],
            "deployments":[{"deployment_id":"speech","offering_id":"speech","connection_id":"speech",
                "wire_model_id":"fixture-speech-wire","priority":1,"max_output_tokens":256,
                "identity_confidence":"high","probe_status":"passed"}],
        });
        if case == Case::PricedAudio {
            speech_catalog["models"][0]["media_pricing"] =
                json!({"currency":"USD","rates":[{"unit":"per_million_characters","price":10}]});
        }
        for (table, rows) in speech_catalog.as_object().unwrap() {
            catalog["document"][table]
                .as_array_mut()
                .unwrap()
                .extend(rows.as_array().unwrap().iter().cloned());
        }
    }
    let speech = (case == Case::Audio).then(|| speech_provider(speech_listener.take().unwrap()));
    seed(
        "model_routing.commit",
        catalog.clone(),
        "priced-podcast-writer",
    );
    for (owner, hash, text) in [(1, HASH, SOURCE), (2, FOREIGN, "Private foreign report.")] {
        seed(
            "paper.report.upsert",
            json!({
                "user_id":owner,"paper_hash":hash,"lang":"en","report":format!("# Violet lattice\n{text}"),
                "meta":{},"created_at":10,
            }),
            hash,
        );
    }

    let (called, observed) = std::sync::mpsc::channel();
    let (release, permit) = std::sync::mpsc::channel();
    let (closed, observed_close) = std::sync::mpsc::channel();
    let request_listener = listener.try_clone().unwrap();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = request_listener.accept() {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut size = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        size = value.trim().parse().unwrap();
                    }
                }
            }
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            called
                .send(serde_json::from_slice::<Value>(&bytes).unwrap())
                .unwrap();
            if case == Case::Stop {
                let mut byte = [0; 1];
                assert_eq!(
                    reader.read(&mut byte).unwrap(),
                    0,
                    "Stop must close the provider connection"
                );
                let _ = closed.send(());
                return;
            }
            permit.recv_timeout(Duration::from_secs(10)).unwrap();
            let text = "The authors compare the lattice with a reference and then explain what the observations can establish. ";
            let segments = ["cold_open", "problem", "method", "experiments", "recap"]
                .iter()
                .map(|section| {
                    let opening = if *section == "cold_open" {
                        "The authors observed 12 independent samples. "
                    } else {
                        ""
                    };
                    json!({"section":section,"text":format!("{opening}{}", text.repeat(9))})
                })
                .collect::<Vec<_>>();
            let script = json!({"title":"The violet lattice","segments":segments});
            let body = json!({"choices":[{"message":{"content":script.to_string()}}]}).to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });

    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("tts.json"),
        json!({"default_voice":"cedar custom","max_input_chars":2000}).to_string(),
    )
    .unwrap();
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let body = |hash| {
        json!({"paper_hash":hash,"mode":"short","lang":"en","voice":"cedar custom",
                            "model":"fixture-voice","force":false})
        .to_string()
    };
    let post = |server: &RunningServer, path, hash| {
        json_response(
            &request_with_body(server.address, "POST", path, None, &body(hash)),
            200,
        )["data"]
            .clone()
    };
    if case == Case::PricedAudio {
        let response = request_with_body(server.address, "POST", START, None, &body(HASH));
        let listener = speech_listener.take().unwrap();
        if response.starts_with("HTTP/1.1 200 ") {
            // Keep the local provider reachable to witness an unexpected paid dispatch.
            let paid_requests = speech_provider(listener);
            observed.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
            release.send(()).unwrap();
            for _ in 0..5 {
                let spoken = paid_requests.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
                assert_eq!(spoken["model"], "fixture-speech-wire");
            }
            panic!("HTTP 200 admitted and dispatched media-priced speech: {response}");
        }
        let refusal = json_response(&response, 503);
        assert!(refusal["detail"]
            .as_str()
            .unwrap()
            .contains("explicit zero"));
        assert_eq!(post(&server, LOOKUP, HASH)["found"], false);
        assert!(
            observed.try_recv().is_err(),
            "script provider was contacted"
        );
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        return;
    }
    let start = post(&server, START, HASH);
    let id = start["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("Start response {start}"));
    let request = observed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(
        request["messages"].to_string().contains(SOURCE),
        "{request}"
    );
    let stop = |id| {
        request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/paper/podcast/abort/{id}"),
            None,
            "{}",
        )
    };
    let poll = || {
        json_response(
            &get(
                server.address,
                &format!("/api/v4/paper/podcast/poll?task_id={id}"),
            ),
            200,
        )
    };
    if case == Case::Stop {
        assert_eq!(poll()["data"]["status"], "running");
        json_response(&stop("unknown-podcast"), 404);
        let confirmed = json_response(&stop(id), 200);
        assert_eq!(confirmed["data"], json!({"aborted":true,"task_id":id}));
        observed_close.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        assert_eq!(json_response(&stop(id), 200)["data"], confirmed["data"]);
        assert_eq!(poll()["data"]["status"], "aborted");
        assert!(poll()["data"]["script"].is_null());
        drop(server);
        let cold = start_server_at_connection(root, connection, |_, _| {});
        assert_eq!(post(&cold, LOOKUP, HASH)["found"], false);
        let transcript =
            format!("/api/v4/paper/podcast/script?paper_hash={HASH}&mode=short&lang=en");
        json_response(&get(cold.address, &transcript), 404);
        if let Some(authority) = authority {
            assert!(!authority
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|(op, _)| op == "paper.podcast.upsert"));
        }
        return;
    }
    let duplicate = post(&server, START, HASH);
    let live_response = request_with_body(server.address, "POST", LOOKUP, None, &body(HASH));
    let storage = authority.map(|authority| {
        let (arrived, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "paper.podcast.upsert",
            kind: None,
            disconnect: false,
            arrived,
            release: released,
        });
        (reached, release)
    });
    release.send(()).unwrap();
    if let Some((reached, release)) = storage {
        let command_id = reached
            .recv_timeout(HTTP_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(command_id, format!("paper-podcast-script:{id}"));
        let awaiting_storage = json_response(
            &get(
                server.address,
                &format!("/api/v4/paper/podcast/poll?task_id={id}"),
            ),
            200,
        );
        assert_eq!(awaiting_storage["data"]["status"], "running");
        assert!(awaiting_storage["data"]["script"].is_null());
        json_response(&stop(id), 409);
        release.send(()).unwrap();
    }
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    let terminal = loop {
        let value = poll();
        if value["data"]["status"] != "running" {
            break value["data"].clone();
        }
        assert!(Instant::now() < deadline, "Podcast still running: {value}");
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(terminal["status"], "done", "{terminal}");
    json_response(&stop(id), 409);
    drop(server);
    let cold = start_server_at_connection(root, connection, |_, _| {});
    let reopened = post(&cold, LOOKUP, HASH);
    assert_eq!(
        reopened["scriptOnly"],
        case != Case::Audio,
        "Cold lookup mismatch: {reopened}"
    );
    assert_eq!(reopened["script"], terminal["script"]);
    let transcript = json_response(
        &get(
            cold.address,
            &format!("/api/v4/paper/podcast/script?paper_hash={HASH}&mode=short&lang=en"),
        ),
        200,
    );
    assert_eq!(transcript["data"]["script"], terminal["script"]);
    assert_eq!(transcript["data"]["meta"], terminal["meta"]);

    assert_eq!(reopened["script"]["title"], "The violet lattice");
    assert_eq!(terminal["scriptOnly"], case != Case::Audio);
    if let Some(speech) = speech {
        verify_audio(&cold, &reopened, &terminal, speech);
    } else {
        assert_eq!(reopened["audioUrl"], "");
    }
    assert!(
        request["messages"].to_string().contains(SOURCE),
        "{request}"
    );
    assert_eq!(duplicate["task_id"], id);
    let live = &json_response(&live_response, 200)["data"];
    assert_eq!(live["task_id"], id);
    assert_eq!(live["running"], true);
    assert_eq!(post(&cold, START, HASH)["cached"], true);
    assert_eq!(post(&cold, START, FOREIGN)["report_required"], true);
    catalog["expected_revision"] = json!(1);
    catalog["document"]["revision"] = json!(2);
    let unpriced = if case == Case::Audio { 1 } else { 0 };
    catalog["document"]["offerings"][unpriced]["actual_pricing"] =
        json!({"output":0,"currency":"USD"});
    seed("model_routing.commit", catalog, "unpriced-podcast-writer");
    let refused = request_with_body(
        cold.address,
        "POST",
        START,
        None,
        &json!({
            "paper_hash":HASH,"mode":"short","lang":"en","voice":"cedar custom",
            "model":"fixture-voice","force":true,
        })
        .to_string(),
    );
    let refused = json_response(&refused, 503);
    assert!(refused["detail"]
        .as_str()
        .unwrap()
        .contains("explicit zero"));
    assert_eq!(post(&cold, LOOKUP, HASH)["script"], reopened["script"]);
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

const WAV: &[u8] = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\x20\x00\x10\x00";

fn speech_provider(listener: TcpListener) -> mpsc::Receiver<Value> {
    let (send, received) = mpsc::channel();
    thread::spawn(move || {
        for index in 0..5_u8 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /audio/speech "), "{line}");
            let mut size = 0;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        size = value.trim().parse().unwrap();
                    }
                }
            }
            let mut request = vec![0; size];
            reader.read_exact(&mut request).unwrap();
            send.send(serde_json::from_slice(&request).unwrap())
                .unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", WAV.len()).unwrap();
            let mut wav = WAV.to_vec();
            wav[44] += index;
            stream.write_all(&wav).unwrap();
        }
    });
    received
}

fn verify_audio(
    cold: &RunningServer,
    reopened: &Value,
    terminal: &Value,
    speech: mpsc::Receiver<Value>,
) {
    assert_eq!(reopened["audioUrl"], terminal["audioUrl"]);
    assert_eq!(reopened["durationSec"], terminal["durationSec"]);
    assert_eq!(terminal["meta"]["timelineV1"]["basis"], "measured_pcm");
    assert_eq!(
        terminal["meta"]["timelineV1"]["segments"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert!(reopened["durationSec"].as_f64().unwrap() > 0.001);
    let scripts = terminal["script"]["segments"].as_array().unwrap();
    let requests = (0..5)
        .map(|_| speech.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap())
        .collect::<Vec<_>>();
    for (request, script) in requests.iter().zip(scripts) {
        assert_eq!(request["model"], "fixture-speech-wire");
        assert_eq!(request["voice"], "cedar custom");
        assert_eq!(request["input"], script["text"]);
        assert_eq!(request["response_format"], "wav");
    }
    let audio = reopened["audioUrl"].as_str().unwrap();
    assert!(audio.ends_with("/short/en/cedar%20custom"), "{audio}");
    for (index, segment) in terminal["meta"]["timelineV1"]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let frame = (segment["startSec"].as_f64().unwrap() * 8000.0).round() as usize;
        let offset = 44 + frame * 2;
        let end = offset + 3;
        let mut socket = TcpStream::connect(cold.address).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "GET {audio} HTTP/1.1\r\nHost: test\r\nRange: bytes={offset}-{end}\r\nConnection: close\r\n\r\n").unwrap();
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
        assert_eq!(
            &response[headers + 4..],
            &[WAV[44] + index as u8, WAV[45], WAV[46], WAV[47]]
        );
    }
}
