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
}

#[test]
fn paper_podcast_script_persists_through_sqlite() {
    check_sqlite(Case::Publish);
}

#[test]
fn paper_podcast_stop_cancels_owned_provider_through_sqlite() {
    check_sqlite(Case::Stop);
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
        json!({"default_voice":"cedar custom"}).to_string(),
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
    let terminal = (0..100)
        .find_map(|_| {
            let value = json_response(
                &get(
                    server.address,
                    &format!("/api/v4/paper/podcast/poll?task_id={id}"),
                ),
                200,
            );
            if value["data"]["status"] == "running" {
                thread::sleep(Duration::from_millis(25));
                None
            } else {
                Some(value["data"].clone())
            }
        })
        .expect("Podcast task should settle");
    assert_eq!(terminal["status"], "done", "{terminal}");
    json_response(&stop(id), 409);
    drop(server);
    let cold = start_server_at_connection(root, connection, |_, _| {});
    let reopened = post(&cold, LOOKUP, HASH);
    assert_eq!(
        reopened["scriptOnly"], true,
        "Cold lookup dropped the script: {reopened}"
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
    assert_eq!(reopened["audioUrl"], "");
    assert_eq!(terminal["scriptOnly"], true);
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
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({"output":0,"currency":"USD"});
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
