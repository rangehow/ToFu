#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use tofu_channels_router::channels::github::{marker_suffix, outbox_marker};
use tofu_channels_router::channels::github_sender::{
    GitHubOutbound, GitHubOutbox, GitHubRequest, GitHubRequestError, GitHubResponse, GitHubVault,
};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const FIRST: &str = "ob0123456789abcdef0123456789abcdef";
const SECOND: &str = "ob0123456789abcdef0123456789abcde0";
const THIRD: &str = "ob0123456789abcdef0123456789abcde1";
// Deterministic, encrypted fake credentials with a public test key.
const VAULT_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const TOKEN_ONE: &str = "gAAAAABlU_EAAAECAwQFBgcICQoLDA0OD5VMxsr9elVxDA1r_k9V1uVi9MmX_kyz2LHW8Y-3z-fROVNMSA0Yx-N6hDt_dB9SnPrt3tYEZRnCFIxTnnadml4=";
const TOKEN_TWO: &str = "gAAAAABlU_EAAAECAwQFBgcICQoLDA0OD5VMxsr9elVxDA1r_k9V1uXeDGOyiugP1KUddpU8tAIhlhu_FcE4LnST9xYsNkp8RjsTQcYTmscDC0vHS2RKGoY=";
const THREAD: &str = "github:foo/bar#12";

struct Store {
    dir: TempDir,
    lease: Option<UnixStream>,
    daemon: Option<JoinHandle<()>>,
    client: Arc<StorageV2Client>,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("database");
        drop(Engine::initialize(&database).unwrap());
        let config = DaemonConfig::new(&database, 7, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let daemon = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let ready: Value = serde_json::from_str(&line).unwrap();
        let port = ready["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let store = Self {
            dir,
            lease: Some(lease),
            daemon: Some(daemon),
            client,
        };
        put(
            &store.client,
            "u7/account/github",
            json!({
                "enabled": true,
                "identity": {"uid": "19"},
                "credential": {"name": "channel.u7.github.token"}
            }),
        );
        store
    }

    fn queue(&self, id: &str, thread: &str, seq: u64, state: &str) {
        self.queue_for("u7", id, thread, seq, state);
    }

    fn queue_for(&self, owner: &str, id: &str, thread: &str, seq: u64, state: &str) {
        put(
            &self.client,
            &format!("{owner}/outbox/{id}"),
            json!({
                "state": state, "id": id, "thread": thread, "queueSeq": seq,
                "text": "[Tofu 代发] test"
            }),
        );
        put(
            &self.client,
            &index_key(owner, id, thread, seq),
            json!({"itemId": id}),
        );
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.lease.take();
        self.daemon.take().unwrap().join().unwrap();
    }
}

fn write_vault(config_dir: &std::path::Path, encrypted: &str) {
    std::fs::write(
        config_dir.join("credentials_vault.json"),
        json!({
            "entries": {
                "channel.u7.github.token": {"ct": encrypted},
                "channel.u8.github.token": {"ct": TOKEN_TWO},
                "skill.reserved": {"ct": TOKEN_TWO},
                "existing": {"ct": TOKEN_TWO}
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn index_key(owner: &str, id: &str, thread: &str, seq: u64) -> String {
    format!("{owner}/outbox-active/{thread}/{seq:020}-{id}")
}

fn put(client: &StorageV2Client, key: &str, value: Value) {
    let payload = json!({"namespace": "channels.v1", "key": key, "value": value});
    client
        .command("record.put", payload.as_object(), None, None)
        .unwrap();
}

fn get(client: &StorageV2Client, key: &str) -> Value {
    let payload = json!({"namespace": "channels.v1", "key": key});
    client
        .query("record.get", payload.as_object(), None, None)
        .unwrap()
}

fn item(client: &StorageV2Client, id: &str) -> Value {
    get(client, &format!("u7/outbox/{id}"))["value"].clone()
}

fn response(status: i64, body: Value, headers: &[(&str, &str)]) -> GitHubResponse {
    GitHubResponse {
        status,
        body,
        headers: headers
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect(),
    }
}

fn comment(id: i64, user: i64, marker: &str) -> Value {
    json!({"id": id, "created_at": "2025-01-02T00:00:00Z", "user": {"id": user},
        "body": format!("[Tofu 代发] test{}", marker_suffix(marker))})
}

struct MockOutbound<F>(F);

impl<F> GitHubOutbound for MockOutbound<F>
where
    F: Fn(GitHubRequest<'_>) -> Result<GitHubResponse, GitHubRequestError> + Send + Sync,
{
    fn request(&self, request: GitHubRequest<'_>) -> Result<GitHubResponse, GitHubRequestError> {
        assert_eq!(request.owner_id, 7);
        assert_eq!(request.credential_name, "channel.u7.github.token");
        assert_eq!(request.api_version, "2022-11-28");
        assert_eq!(request.url.host_str(), Some("api.github.com"));
        (self.0)(request)
    }
}

fn executor<F>(client: &Arc<StorageV2Client>, request: F) -> GitHubOutbox
where
    F: Fn(GitHubRequest<'_>) -> Result<GitHubResponse, GitHubRequestError> + Send + Sync + 'static,
{
    GitHubOutbox::new(client.clone(), Arc::new(MockOutbound(request)))
}

#[test]
fn storage_claim_precedes_loopback_comment_and_receipt_survives_a_fresh_runner() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    store.queue_for("u8", SECOND, THREAD, 1, "queued");
    store.queue(THIRD, "dx:gid:12", 1, "queued");
    let config_dir = store.dir.path();
    std::fs::write(config_dir.join(".credentials_vault.key"), VAULT_KEY).unwrap();
    write_vault(config_dir, TOKEN_ONE);
    let vault = GitHubVault::new(store.client.clone(), config_dir);
    let authority = store.client.clone();
    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = mock.local_addr().unwrap();
    let http = thread::spawn(move || {
        let (stream, _) = mock.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut stream = BufReader::new(stream);
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(stream.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        assert!(request.starts_with("POST /repos/foo/bar/issues/12/comments HTTP/1.1\r\n"));
        assert!(request.contains("X-GitHub-Api-Version: 2022-11-28"));
        assert!(request.contains("Authorization: Bearer native-mock-github-token-one"));
        let length = request
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["body"],
            format!("[Tofu 代发] test{}", marker_suffix(FIRST))
        );
        assert_eq!(item(&authority, FIRST)["state"], "sending");
        let receipt = comment(321, 19, FIRST).to_string();
        write!(
            stream.get_mut(),
            "HTTP/1.1 201 Created\r\nContent-Length: {}\r\n\r\n{}",
            receipt.len(),
            receipt
        )
        .unwrap();
    });
    executor(&store.client, move |request| {
        // This mock authority maps the synthetic HTTPS origin to its private
        // local transport. No test can connect to the actual GitHub URL.
        let mut transport = TcpStream::connect(endpoint).unwrap();
        transport
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let token = vault
            .resolve(&request)
            .unwrap()
            .expect("enabled account credential");
        let body = request.body.unwrap().to_string();
        write!(
            transport,
            "POST {} HTTP/1.1\r\nX-GitHub-Api-Version: {}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{}",
            request.url.path(),
            request.api_version,
            token.as_str(),
            body.len(),
            body
        )
        .unwrap();
        let mut raw = String::new();
        transport.read_to_string(&mut raw).unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        Ok(response(status, serde_json::from_str(body).unwrap(), &[]))
    })
    .run_pass()
    .unwrap();
    http.join().unwrap();
    let receipt = item(&store.client, FIRST);
    assert_eq!(receipt["state"], "sent");
    assert_eq!(receipt["externalId"], "1735776000200000000000000000321");
    assert!(get(&store.client, &index_key("u7", FIRST, THREAD, 1)).is_null());
    assert_eq!(
        get(&store.client, &format!("u8/outbox/{SECOND}"))["value"]["state"],
        "queued"
    );
    assert_eq!(item(&store.client, THIRD)["state"], "queued");
    executor(&store.client, |_| {
        panic!("sent comment must not be replayed")
    })
    .run_pass()
    .unwrap();
}

#[test]
fn unknown_submission_reconciles_after_restart_and_never_reposts_on_insufficient_evidence() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    store.queue(SECOND, THREAD, 2, "queued");
    executor(&store.client, |request| {
        assert!(request.body.is_some());
        Err(GitHubRequestError::Ambiguous)
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, FIRST)["state"], "unknown");
    assert_eq!(item(&store.client, SECOND)["state"], "queued");

    // The response carried our marker, but its author was another account.
    executor(&store.client, |request| {
        assert!(request.body.is_none());
        Ok(response(200, json!([comment(10, 8, FIRST)]), &[]))
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, FIRST)["state"], "unknown");

    executor(&store.client, |request| {
        if let Some(body) = request.body {
            assert_eq!(outbox_marker(body["body"].as_str().unwrap()), SECOND);
            return Ok(response(201, comment(11, 19, SECOND), &[]));
        }
        if request.url.query() == Some("page=2") {
            return Ok(response(200, json!([comment(10, 19, FIRST)]), &[]));
        }
        assert_eq!(request.url.query(), Some("per_page=100"));
        Ok(response(
            200,
            json!([]),
            &[(
                "link",
                "<https://api.github.com/repos/foo/bar/issues/12/comments?page=2>; rel=\"next\"",
            )],
        ))
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, FIRST)["state"], "sent");
    assert_eq!(item(&store.client, SECOND)["state"], "sent");
}

#[test]
fn concurrent_claimants_and_cross_origin_redirect_never_repeat_post() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    let requests = Arc::new(AtomicUsize::new(0));
    let gateway = Arc::new(Barrier::new(3));
    thread::scope(|scope| {
        for _ in 0..2 {
            let requests = requests.clone();
            let gateway = gateway.clone();
            let runner = executor(&store.client, move |request| {
                if request.body.is_some() {
                    assert_eq!(requests.fetch_add(1, Ordering::SeqCst), 0);
                    return Ok(response(
                        307,
                        Value::Null,
                        &[("location", "https://wrong.example/")],
                    ));
                }
                Ok(response(200, json!([]), &[]))
            });
            scope.spawn(move || {
                gateway.wait();
                runner.run_pass().unwrap();
            });
        }
        gateway.wait();
    });
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(item(&store.client, FIRST)["state"], "unknown");
}

#[test]
fn rate_limited_post_keeps_its_resume_time_in_durable_storage() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    store.queue(SECOND, "github:foo/bar#13", 1, "queued");
    let result = executor(&store.client, |request| {
        assert_eq!(request.url.path(), "/repos/foo/bar/issues/12/comments");
        Ok(response(429, Value::Null, &[("retry-after", "99")]))
    })
    .run_pass()
    .unwrap();
    let unknown = item(&store.client, FIRST);
    assert_eq!(unknown["state"], "unknown");
    assert_eq!(unknown["notBeforeMs"].as_i64(), result.retry_at_ms);
    assert_eq!(item(&store.client, SECOND)["state"], "queued");
    let fresh = executor(&store.client, |_| panic!("durable rate pause ignored"))
        .run_pass()
        .unwrap();
    assert_eq!(fresh, result);
}

#[test]
fn unrelated_stale_and_malformed_markers_cannot_break_history_processing() {
    let malformed = format!("<!-- tofuOutbox:ob{}你好 -->", "0".repeat(31));
    assert!(outbox_marker(&malformed).is_empty());
    assert_eq!(
        outbox_marker(&format!("{malformed}{}", marker_suffix(FIRST))),
        FIRST
    );
}

#[test]
fn invalid_reply_fails_while_untranslated_router_reply_preserves_original_text() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    store.queue(SECOND, THREAD, 2, "queued");
    let mut reply = item(&store.client, FIRST);
    reply["replyTo"] = json!("111");
    put(&store.client, &format!("u7/outbox/{FIRST}"), reply);
    let mut untranslated = item(&store.client, SECOND);
    untranslated["origin"]["kind"] = json!("router_reply");
    put(&store.client, &format!("u7/outbox/{SECOND}"), untranslated);

    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_ref = Arc::clone(&sent);
    executor(&store.client, move |request| {
        if let Some(body) = request.body {
            sent_ref
                .lock()
                .unwrap()
                .push(body["body"].as_str().unwrap_or_default().to_owned());
            Ok(response(201, comment(7001, 19, SECOND), &[]))
        } else {
            Ok(response(200, json!([]), &[]))
        }
    })
    .run_pass()
    .unwrap();
    let reply = item(&store.client, FIRST);
    assert_eq!(reply["state"], "failed");
    assert_eq!(reply["error"], "invalid_input");
    let second = item(&store.client, SECOND);
    assert_eq!(second["state"], "sent");
    assert!(second["externalId"]
        .as_str()
        .is_some_and(|id| id.ends_with("7001")));
    assert_eq!(second["deliveryTextReady"], true);
    let bodies = sent.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("[Tofu 代发] test"));
}

#[test]
fn vault_reads_the_current_credential_only_for_the_enabled_owner_and_origin() {
    let store = Store::new();
    let config_dir = store.dir.path();
    let vault = GitHubVault::new(store.client.clone(), config_dir);
    let base = url::Url::parse("https://api.github.com").unwrap();
    let approved = base.join("/repos/foo/bar/issues/12/comments").unwrap();
    let wrong_origin = url::Url::parse("https://evil.example").unwrap();
    let mut request = GitHubRequest {
        owner_id: 7,
        credential_name: "channel.u7.github.token",
        github_user_id: "19",
        api_base_url: &base,
        url: &approved,
        api_version: "2022-11-28",
        body: None,
    };
    write_vault(config_dir, TOKEN_ONE);
    assert!(vault.resolve(&request).unwrap().is_none());
    assert!(!config_dir.join(".credentials_vault.key").exists());
    std::fs::write(config_dir.join(".credentials_vault.key"), VAULT_KEY).unwrap();
    assert_eq!(
        vault.resolve(&request).unwrap().unwrap().as_str(),
        "native-mock-github-token-one"
    );
    write_vault(config_dir, TOKEN_TWO);
    assert_eq!(
        vault.resolve(&request).unwrap().unwrap().as_str(),
        "native-mock-github-token-two"
    );
    put(
        &store.client,
        "u7/account/github",
        json!({
            "enabled":true, "identity":{"uid":"19"}, "credential":{
                "name":"channel.u7.github.token", "managed":true,
                "verifiedFingerprint":tofu_channels_router::channels::github::token_fingerprint("native-mock-github-token-one")
            }
        }),
    );
    assert!(vault.resolve(&request).unwrap().is_none());
    write_vault(config_dir, TOKEN_ONE);
    assert!(vault.resolve(&request).unwrap().is_some());
    request.owner_id = 8;
    assert!(vault.resolve(&request).unwrap().is_none());
    request.owner_id = 7;
    request.github_user_id = "4";
    assert!(vault.resolve(&request).unwrap().is_none());
    request.github_user_id = "19";
    request.url = &wrong_origin;
    assert!(vault.resolve(&request).unwrap().is_none());
    request.url = &approved;

    for (name, allowed) in [
        ("channel.u8.github.token", false),
        ("skill.reserved", false),
        ("existing", true),
    ] {
        put(
            &store.client,
            "u7/account/github",
            json!({
                "enabled": true, "identity": {"uid": "19"}, "credential": {"name": name}
            }),
        );
        request.credential_name = name;
        assert_eq!(vault.resolve(&request).unwrap().is_some(), allowed);
    }
    put(
        &store.client,
        "u7/account/github",
        json!({
            "enabled": false, "identity": {"uid": "19"}, "credential": {"name": "existing"}
        }),
    );
    assert!(vault.resolve(&request).unwrap().is_none());
}

#[test]
fn a_proven_unsent_request_stays_queued_until_the_shared_recovery_time() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    let result = executor(&store.client, |_| {
        Err(GitHubRequestError::NotSubmitted {
            retry_after_ms: Some(60_000),
        })
    })
    .run_pass()
    .unwrap();
    let mut queued = item(&store.client, FIRST);
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["error"], "not_connected");
    assert_eq!(queued["notBeforeMs"].as_i64(), result.retry_at_ms);
    executor(&store.client, |_| {
        panic!("retry ran ahead of the circuit reopening")
    })
    .run_pass()
    .unwrap();

    queued["notBeforeMs"] = json!(1);
    put(&store.client, &format!("u7/outbox/{FIRST}"), queued);
    executor(&store.client, |request| {
        assert!(request.body.is_some());
        Ok(response(201, comment(20, 19, FIRST), &[]))
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, FIRST)["state"], "sent");
}

#[test]
fn an_unknown_submission_restarts_read_only_at_the_shared_recovery_time() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "queued");
    executor(&store.client, |request| {
        assert!(request.body.is_some());
        Err(GitHubRequestError::Ambiguous)
    })
    .run_pass()
    .unwrap();
    let before = item(&store.client, FIRST);
    assert_eq!(before["state"], "unknown");

    let deferred = executor(&store.client, |request| {
        assert!(request.body.is_none());
        Err(GitHubRequestError::NotSubmitted {
            retry_after_ms: Some(60_000),
        })
    })
    .run_pass()
    .unwrap();
    let mut waiting = item(&store.client, FIRST);
    let at = waiting["notBeforeMs"]
        .as_i64()
        .expect("durable route retry time");
    assert_eq!(deferred.retry_at_ms, Some(at));
    assert_eq!(waiting["state"], "unknown");
    assert_eq!(waiting["error"], before["error"]);
    assert_eq!(
        waiting["githubDeliveryBinding"],
        before["githubDeliveryBinding"]
    );
    assert_eq!(
        get(&store.client, &index_key("u7", FIRST, THREAD, 1))["value"]["itemId"],
        FIRST
    );

    let early = executor(&store.client, |_| panic!("early restart reached GitHub"))
        .run_pass()
        .unwrap();
    assert_eq!(early.retry_at_ms, Some(at));

    // Advance this item's durable wake time without waiting for a real circuit timer.
    waiting["notBeforeMs"] = json!(1);
    put(&store.client, &format!("u7/outbox/{FIRST}"), waiting);
    executor(&store.client, |request| {
        assert!(
            request.body.is_none(),
            "the uncertain POST must never be repeated"
        );
        Ok(response(200, json!([comment(20, 19, FIRST)]), &[]))
    })
    .run_pass()
    .unwrap();
    let sent = item(&store.client, FIRST);
    assert_eq!(sent["state"], "sent");
    assert!(sent["notBeforeMs"].is_null());
    assert!(get(&store.client, &index_key("u7", FIRST, THREAD, 1)).is_null());
}

#[test]
fn a_rate_limit_refusal_can_retry_only_after_complete_history() {
    let store = Store::new();
    store.queue(FIRST, THREAD, 1, "unknown");
    store.queue(SECOND, "github:foo/bar#13", 1, "sending");
    let mut interrupted = item(&store.client, SECOND);
    interrupted["error"] = json!("rate_limited");
    put(&store.client, &format!("u7/outbox/{SECOND}"), interrupted);
    let mut paused = item(&store.client, FIRST);
    paused["error"] = json!("rate_limited");
    put(&store.client, &format!("u7/outbox/{FIRST}"), paused);

    executor(&store.client, |request| {
        assert!(request.body.is_none());
        Ok(response(500, Value::Null, &[]))
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, FIRST)["state"], "unknown");

    let report = executor(&store.client, |request| {
        assert!(request.body.is_none());
        Ok(response(200, json!([]), &[]))
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, SECOND)["state"], "sending");
    assert_eq!(item(&store.client, FIRST)["state"], "queued");
    assert!(report.retry_at_ms.is_some());
    executor(&store.client, |request| {
        if request.url.path().ends_with("/13/comments") {
            assert!(request.body.is_none());
            return Ok(response(200, json!([]), &[]));
        }
        assert!(request.body.is_some());
        Ok(response(201, comment(111, 19, FIRST), &[]))
    })
    .run_pass()
    .unwrap();
    assert_eq!(item(&store.client, FIRST)["state"], "sent");
}
