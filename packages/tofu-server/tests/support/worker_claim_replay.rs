//! Verify a lost successful claim reply through each real storage authority.
use super::manual_compaction_sql::{read_frame as read_sql_frame, Sidecar};
use super::swarm_dispatch::connect_authority;
use super::*;
use tofu_core_rs::engine::serve::WORKER_LEASE_MS;
use tofu_core_rs::engine::storage_v2::claim_next_worker_job;

const OPERATION: &str = "worker_job.claim_next";
const KIND: &str = "fixture-claim-replay";
const COMMAND: &str = "claim-with-lost-reply";

struct ReplyFault {
    dropped: AtomicBool,
    observed: mpsc::Sender<(String, Value, Value)>,
}

impl ReplyFault {
    fn discard_once(&self, command: &str, payload: Value, result: Value) -> bool {
        self.observed
            .send((command.to_owned(), payload, result))
            .unwrap();
        !self.dropped.swap(true, Ordering::AcqRel)
    }
}

fn forward(
    mut client: TcpStream,
    mut upstream: TcpStream,
    sqlite: bool,
    fault: &ReplyFault,
) -> std::io::Result<()> {
    if sqlite {
        while let Ok(frame) = read_sql_frame(&mut client) {
            let request: Value = serde_json::from_slice(&frame[4..])?;
            upstream.write_all(&frame)?;
            let reply = read_sql_frame(&mut upstream)?;
            if request["operation"] == OPERATION {
                let response: Value = serde_json::from_slice(&reply[4..])?;
                if response["ok"] == true
                    && fault.discard_once(
                        request["command_id"].as_str().unwrap(),
                        request["payload"].clone(),
                        response["result"].clone(),
                    )
                {
                    return Ok(());
                }
            }
            client.write_all(&reply)?;
        }
    } else {
        while let Ok(frame) = read_frame(&mut client) {
            write_frame(&mut upstream, &frame)?;
            let reply = read_frame(&mut upstream)?;
            if let (Message::Request(request), Message::Response(response)) = (&frame, &reply) {
                if request.operation == OPERATION
                    && response.status == 0
                    && fault.discard_once(
                        request.command_id.as_deref().unwrap(),
                        serde_json::from_slice(&request.payload)?,
                        serde_json::from_slice(&response.payload)?,
                    )
                {
                    return Ok(());
                }
            }
            write_frame(&mut client, &reply)?;
        }
    }
    Ok(())
}

#[test]
fn sqlite_lost_claim_reply_replays_the_committed_fence() {
    verify_lost_claim_reply(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_lost_claim_reply_replays_the_committed_fence() {
    verify_lost_claim_reply(false);
}

fn verify_lost_claim_reply(sqlite: bool) {
    let root = scratch("worker-claim-replay");
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let upstream = sql
        .as_ref()
        .map(|sql| SocketAddr::from(([127, 0, 0, 1], sql.authority.port)))
        .unwrap_or_else(|| native.as_ref().unwrap().address);
    let mut connection =
        json!({"host":"127.0.0.1","port":upstream.port(),"token":TOKEN,"ownerId":1});
    if sqlite {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["tenantId"] = json!(1);
    }
    let direct = connect_authority(&root, &connection);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for (task, priority) in [("first-claim", 100), ("next-claim", 90)] {
        let payload = json!({"task_id":task,"user_id":1,"task_kind":KIND,
            "idempotency_key":task,"now_ms":now,"priority":priority,"payload":{}});
        assert_eq!(
            direct
                .command("worker_job.enqueue", payload.as_object(), Some(task), None)
                .unwrap()["created"],
            true
        );
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (observed, claims) = mpsc::channel();
    let fault = Arc::new(ReplyFault {
        dropped: AtomicBool::new(false),
        observed,
    });
    let stopping = Arc::new(AtomicBool::new(false));
    let relay = {
        let stopping = Arc::clone(&stopping);
        thread::spawn(move || {
            for client in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                let Ok(client) = client else { break };
                let fault = Arc::clone(&fault);
                thread::spawn(move || {
                    if let Ok(authority) = TcpStream::connect(upstream) {
                        let _ = forward(client, authority, sqlite, &fault);
                    }
                });
            }
        })
    };
    let _relay = FakeAuthority {
        port,
        seen: Default::default(),
        pause: Default::default(),
        listener: Some((stopping, relay)),
    };
    connection["port"] = json!(port);
    let client = connect_authority(&root, &connection);
    let returned = claim_next_worker_job(
        &client,
        "stable-claim-worker",
        &[KIND],
        now,
        WORKER_LEASE_MS,
        COMMAND,
    )
    .unwrap();
    let first = claims.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
    let retry = claims.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
    let claimed_task = first.2["taskId"].as_str().unwrap();
    let pending_task = match claimed_task {
        "first-claim" => "next-claim",
        "next-claim" => "first-claim",
        task => panic!("Unexpected task {task} in the claim receipt"),
    };
    assert_eq!(first.2["fencingToken"], 1);
    assert_eq!(first.0, retry.0, "retry changed the command identity");
    assert_eq!(first.1, retry.1, "retry changed the command payload");
    assert_eq!(retry.2, first.2, "retry consumed another physical claim");
    assert_eq!(returned, first.2);
    let pending = json!({"task_id":pending_task,"user_id":1});
    assert_eq!(
        direct
            .query("worker_job.get", pending.as_object(), None, None)
            .unwrap()["status"],
        "queued"
    );
    let next = claim_next_worker_job(
        &direct,
        "stable-claim-worker",
        &[KIND],
        now,
        WORKER_LEASE_MS,
        "next-command",
    )
    .unwrap();
    assert_eq!(next["taskId"], pending_task);
    let empty = "claim-before-any-other-job";
    assert!(claim_next_worker_job(
        &direct,
        "stable-claim-worker",
        &[KIND],
        now,
        WORKER_LEASE_MS,
        empty
    )
    .unwrap()
    .is_null());
    let later = json!({"task_id":"later-claim","user_id":1,"task_kind":KIND,
        "idempotency_key":"later-claim","now_ms":now,"payload":{}});
    assert_eq!(
        direct
            .command(
                "worker_job.enqueue",
                later.as_object(),
                Some("later-claim"),
                None
            )
            .unwrap()["created"],
        true
    );
    let claimed = claim_next_worker_job(
        &direct,
        "stable-claim-worker",
        &[KIND],
        now,
        WORKER_LEASE_MS,
        empty,
    )
    .unwrap();
    assert_eq!(claimed["taskId"], "later-claim");
}
