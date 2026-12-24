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
use tofu_channels_router::channels::github_inbox::GitHubInbox;
use tofu_channels_router::channels::github_sender::{
    GitHubOutbound, GitHubOutbox, GitHubRequest, GitHubRequestError, GitHubResponse, GitHubVault,
};
use tofu_channels_router::channels::pending_delivery;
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

struct ConditionalMockOutbound<F>(F);

impl<F> GitHubOutbound for ConditionalMockOutbound<F>
where
    F: Fn(GitHubRequest<'_>, Option<(&str, &str)>) -> Result<GitHubResponse, GitHubRequestError>
        + Send
        + Sync,
{
    fn request(&self, request: GitHubRequest<'_>) -> Result<GitHubResponse, GitHubRequestError> {
        self.get_conditional(request, None)
    }

    fn get_conditional(
        &self,
        request: GitHubRequest<'_>,
        condition: Option<(&str, &str)>,
    ) -> Result<GitHubResponse, GitHubRequestError> {
        assert_eq!(request.owner_id, 7);
        assert_eq!(request.credential_name, "channel.u7.github.token");
        assert_eq!(request.api_version, "2022-11-28");
        assert_eq!(request.url.host_str(), Some("api.github.com"));
        (self.0)(request, condition)
    }
}

fn inbox<F>(client: &Arc<StorageV2Client>, handler: F) -> GitHubInbox
where
    F: Fn(GitHubRequest<'_>, Option<(&str, &str)>) -> Result<GitHubResponse, GitHubRequestError>
        + Send
        + Sync
        + 'static,
{
    GitHubInbox::new(client.clone(), Arc::new(ConditionalMockOutbound(handler)))
}

fn list_events(client: &StorageV2Client, prefix: &str) -> Vec<Value> {
    let payload =
        json!({"namespace": "channels.v1", "prefix": prefix, "limit": 100, "include_value": true});
    client
        .query("record.list", payload.as_object(), None, None)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn github_inbox_polls_notifications_pr_review_comments_echo_suppression_and_304_etags() {
    let store = Store::new();
    // Seed account with start frontier and owner login `alice` (uid 19).
    put(
        &store.client,
        "u7/account/github",
        json!({
            "enabled": true,
            "frontierAtMs": 1_700_000_000_000i64,
            "identity": {"uid": "19", "mis": "alice"},
            "credential": {"name": "channel.u7.github.token"},
        }),
    );
    // Seed an already-sent outbox item FIRST on THREAD so its echo is suppressed on ingest.
    put(
        &store.client,
        &format!("u7/outbox/{FIRST}"),
        json!({"id": FIRST, "thread": THREAD, "state": "sent"}),
    );

    let pass1 = inbox(&store.client, |req, cond| match req.url.path() {
        "/notifications" => {
            assert_eq!(cond, Some(("If-Modified-Since", "")));
            Ok(response(
                200,
                json!([{
                    "id": "notif-1",
                    "updated_at": "2023-11-14T22:20:00Z",
                    "repository": {"full_name": "Foo/Bar"},
                    "subject": {
                        "type": "PullRequest",
                        "title": "Fix cache",
                        "url": "https://api.github.com/repos/Foo/Bar/pulls/12",
                    }
                }]),
                &[
                    ("last-modified", "Tue, 14 Nov 2023 22:20:00 GMT"),
                    ("x-poll-interval", "60"),
                ],
            ))
        }
        "/repos/foo/bar/issues/12" => Ok(response(
            200,
            json!({
                "id": 1200,
                "number": 12,
                "title": "Fix cache",
                "body": "cc @alice please review",
                "created_at": "2023-11-14T22:14:00Z",
                "user": {"id": 55, "login": "bob"},
                "pull_request": {"url": "https://api.github.com/repos/foo/bar/pulls/12"},
                "html_url": "https://github.com/foo/bar/pull/12",
            }),
            &[],
        )),
        "/repos/foo/bar/issues/12/comments" => Ok(response(
            200,
            json!([
                // 1. Echo of Tofu's own outbox item FIRST by owner uid 19 -> MUST BE SUPPRESSED.
                {
                    "id": 2001,
                    "created_at": "2023-11-14T22:15:00Z",
                    "updated_at": "2023-11-14T22:15:00Z",
                    "user": {"id": 19, "login": "alice"},
                    "body": format!("[Tofu 代发] ack{}", marker_suffix(FIRST)),
                    "html_url": "https://github.com/foo/bar/pull/12#issuecomment-2001",
                },
                // 2. Mention of @alice by bob -> admitted as candidate.
                {
                    "id": 2002,
                    "created_at": "2023-11-14T22:16:00Z",
                    "updated_at": "2023-11-14T22:16:00Z",
                    "user": {"id": 55, "login": "bob"},
                    "body": "@alice ready for merge",
                    "html_url": "https://github.com/foo/bar/pull/12#issuecomment-2002",
                },
                // 3. Unrelated comment without @alice in default mentions mode -> dropped.
                {
                    "id": 2003,
                    "created_at": "2023-11-14T22:17:00Z",
                    "updated_at": "2023-11-14T22:17:00Z",
                    "user": {"id": 55, "login": "bob"},
                    "body": "just pushing a rebase",
                    "html_url": "https://github.com/foo/bar/pull/12#issuecomment-2003",
                },
            ]),
            &[("etag", "\"etag-ic-1\"")],
        )),
        "/repos/foo/bar/pulls/12/comments" => Ok(response(
            200,
            json!([{
                "id": 3002,
                "in_reply_to_id": 3001,
                "created_at": "2023-11-14T22:18:00Z",
                "updated_at": "2023-11-14T22:18:00Z",
                "user": {"id": 55, "login": "bob"},
                "body": "Fixed your review comment",
                "html_url": "https://github.com/foo/bar/pull/12#discussion_r3002",
            }]),
            &[("etag", "\"etag-rc-1\"")],
        )),
        "/repos/foo/bar/pulls/comments/3001" => Ok(response(
            200,
            json!({
                "id": 3001,
                "created_at": "2023-11-14T22:14:30Z",
                "user": {"id": 19, "login": "alice"},
                "body": "Please rename this variable",
            }),
            &[],
        )),
        other => panic!("unexpected GitHub inbox request: {other}"),
    })
    .run_pass(|| true)
    .expect("pass1 succeeds");
    assert!(pass1.is_some(), "next poll wake should be scheduled");

    // Verify account state updated to connected with Last-Modified and advanced frontier.
    let acc = get(&store.client, "u7/account/github")["value"].clone();
    assert_eq!(acc["status"]["state"], json!("connected"));
    assert_eq!(
        acc["poll"]["lastModified"],
        json!("Tue, 14 Nov 2023 22:20:00 GMT")
    );
    assert_eq!(acc["poll"]["intervalS"], json!(60));
    assert!(acc["frontierAtMs"].as_i64().unwrap() > 1_700_000_000_000i64);

    // Verify thread metadata & ETags saved.
    let thread_rec = get(&store.client, &format!("u7/thread/{THREAD}"))["value"].clone();
    assert_eq!(thread_rec["title"], json!("Fix cache"));
    assert_eq!(thread_rec["github"]["isPullRequest"], json!(true));
    assert_eq!(
        thread_rec["github"]["etags"]["issueComments"]["etag"],
        json!("\"etag-ic-1\"")
    );
    assert_eq!(
        thread_rec["github"]["etags"]["reviewComments"]["etag"],
        json!("\"etag-rc-1\"")
    );

    // Exactly 3 pending events admitted (opening post + @alice comment + PR review reply to owner).
    // Echo (2001) and unmentioned comment (2003) must NOT be persisted.
    let events = list_events(&store.client, &format!("u7/event/{THREAD}/"));
    assert_eq!(events.len(), 3);
    let texts: Vec<&str> = events
        .iter()
        .map(|row| row["value"]["text"].as_str().unwrap())
        .collect();
    assert!(texts.iter().any(|t| t.contains("cc @alice please review")));
    assert!(texts.iter().any(|t| t == &"@alice ready for merge"));
    assert!(texts.iter().any(|t| t == &"Fixed your review comment"));
    assert!(texts.iter().all(|t| !t.contains("[Tofu 代发] ack")));
    assert!(texts.iter().all(|t| !t.contains("just pushing a rebase")));
    let review_ev = events
        .iter()
        .find(|row| row["value"]["text"] == json!("Fixed your review comment"))
        .unwrap();
    assert_eq!(review_ev["value"]["replyToSenderId"], json!("19"));
    assert_eq!(review_ev["value"]["disposition"], json!("candidate"));

    // Second pass: watch the thread, make poll due, verify If-Modified-Since + If-None-Match 304 short-circuit.
    let mut acc_due = acc.clone();
    acc_due["poll"]["nextAtMs"] = json!(1);
    put(&store.client, "u7/account/github", acc_due);
    let mut watched_thread = thread_rec.clone();
    watched_thread["mode"] = json!("watch");
    put(
        &store.client,
        &format!("u7/thread/{THREAD}"),
        watched_thread,
    );

    let seen_ims = Arc::new(AtomicUsize::new(0));
    let seen_inm = Arc::new(AtomicUsize::new(0));
    let seen_ims_c = Arc::clone(&seen_ims);
    let seen_inm_c = Arc::clone(&seen_inm);
    inbox(&store.client, move |req, cond| match req.url.path() {
        "/notifications" => {
            assert_eq!(
                cond,
                Some(("If-Modified-Since", "Tue, 14 Nov 2023 22:20:00 GMT"))
            );
            seen_ims_c.fetch_add(1, Ordering::SeqCst);
            Ok(response(304, Value::Null, &[("x-poll-interval", "60")]))
        }
        "/repos/foo/bar/issues/12/comments" | "/repos/foo/bar/pulls/12/comments" => {
            assert_eq!(cond.map(|(h, _)| h), Some("If-None-Match"));
            seen_inm_c.fetch_add(1, Ordering::SeqCst);
            Ok(response(304, Value::Null, &[]))
        }
        other => panic!("unexpected pass2 request: {other}"),
    })
    .run_pass(|| true)
    .expect("pass2 304 succeeds");
    assert_eq!(seen_ims.load(Ordering::SeqCst), 1);
    assert_eq!(seen_inm.load(Ordering::SeqCst), 2);
    assert_eq!(
        list_events(&store.client, &format!("u7/event/{THREAD}/")).len(),
        3
    );
}

#[test]
fn github_inbox_handles_401_rate_limit_cross_origin_redirect_and_404_unavailable() {
    let store = Store::new();
    let base_account = || {
        json!({
            "enabled": true,
            "frontierAtMs": 1_700_000_000_000i64,
            "identity": {"uid": "19", "mis": "alice"},
            "credential": {"name": "channel.u7.github.token"},
        })
    };

    // 1. 401 marks account needs_login without advancing frontier.
    put(&store.client, "u7/account/github", base_account());
    inbox(&store.client, |_, _| Ok(response(401, Value::Null, &[])))
        .run_pass(|| true)
        .expect("401 handled cleanly");
    let after_401 = get(&store.client, "u7/account/github")["value"].clone();
    assert_eq!(after_401["status"]["state"], json!("needs_login"));
    assert_eq!(after_401["frontierAtMs"], json!(1_700_000_000_000i64));

    // 2. 429 records durable providerRetryAtMs and disconnected status.
    put(&store.client, "u7/account/github", base_account());
    let next_429 = inbox(&store.client, |_, _| {
        Ok(response(429, Value::Null, &[("retry-after", "120")]))
    })
    .run_pass(|| true)
    .expect("429 handled cleanly");
    let after_429 = get(&store.client, "u7/account/github")["value"].clone();
    assert_eq!(after_429["status"]["state"], json!("disconnected"));
    assert!(after_429["poll"]["providerRetryAtMs"].as_i64().is_some());
    assert_eq!(after_429["poll"]["nextAtMs"].as_i64(), next_429);

    // 3. Cross-origin 307 redirect on /notifications is refused without following.
    put(&store.client, "u7/account/github", base_account());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    inbox(&store.client, move |_, _| {
        hits_c.fetch_add(1, Ordering::SeqCst);
        Ok(response(
            307,
            Value::Null,
            &[("location", "https://evil.example/steal")],
        ))
    })
    .run_pass(|| true)
    .expect("cross-origin redirect refused");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 4. 404 on a watched thread marks github.unavailable=true so subsequent passes skip it.
    put(&store.client, "u7/account/github", base_account());
    let gone_thread = "github:foo/bar#99";
    put(
        &store.client,
        &format!("u7/thread/{gone_thread}"),
        json!({"key": gone_thread, "kind": "issue", "mode": "watch", "github": {}}),
    );
    inbox(&store.client, |req, _| match req.url.path() {
        "/notifications" => Ok(response(200, json!([]), &[("x-poll-interval", "60")])),
        "/repos/foo/bar/issues/99" => Ok(response(404, Value::Null, &[])),
        other => panic!("unexpected path: {other}"),
    })
    .run_pass(|| true)
    .expect("404 marks thread unavailable");
    assert_eq!(
        get(&store.client, &format!("u7/thread/{gone_thread}"))["value"]["github"]["unavailable"],
        json!(true)
    );
}

#[test]
fn pending_delivery_plans_owner_router_and_subscriber_turns_and_gates_observations() {
    use sha2::{Digest, Sha256};

    let store = Store::new();
    let router_home = "/ws/router-home";

    // 1. Without a Global Router binding, plan returns router_unavailable.
    let no_router = pending_delivery::plan(&store.client, router_home).unwrap();
    assert_eq!(
        no_router,
        json!({"state": "router_unavailable", "plans": []})
    );

    // Seed Global Router conversation + binding; wrong user_id triggers protocol ownership error.
    let binding_key = format!("7:{:x}", Sha256::digest(router_home));
    let put_ns = |ns: &str, key: &str, value: Value| {
        let payload = json!({"namespace": ns, "key": key, "value": value});
        store
            .client
            .command("record.put", payload.as_object(), None, None)
            .unwrap();
    };
    put_ns(
        "project.coordination.binding.v1",
        &binding_key,
        json!({"user_id": 999, "projectPath": router_home, "conversationId": "conv-router"}),
    );
    let mismatch_err = pending_delivery::plan(&store.client, router_home).unwrap_err();
    assert!(mismatch_err.message.contains("ownership mismatch"));

    // Create real router conversation & subscriber conversation in tofu-db.
    let create_conv = |id: &str, settings: Value| {
        let payload = json!({"conv_id": id, "user_id": 7, "title": id, "settings": settings});
        store
            .client
            .command("conversation.create", payload.as_object(), None, None)
            .unwrap();
    };
    create_conv("conv-router", json!({"projectPath": router_home}));
    create_conv("conv-sub", json!({"projectPath": "/ws/proj-a"}));
    put_ns(
        "project.coordination.binding.v1",
        &binding_key,
        json!({"user_id": 7, "projectPath": router_home, "conversationId": "conv-router"}),
    );

    // 2. Disabled GitHub account returns no_enabled_source.
    put(
        &store.client,
        "u7/account/github",
        json!({"enabled": false, "identity": {"uid": "19"}, "credential": {"name": "channel.u7.github.token"}}),
    );
    assert_eq!(
        pending_delivery::plan(&store.client, router_home).unwrap(),
        json!({"state": "no_enabled_source", "plans": []})
    );

    // 3. Enabled account + watched thread with real subscriber + deleted subscriber + valid & forged events.
    put(
        &store.client,
        "u7/account/github",
        json!({"enabled": true, "identity": {"uid": "19", "mis": "alice"}, "credential": {"name": "channel.u7.github.token"}}),
    );
    put(
        &store.client,
        &format!("u7/thread/{THREAD}"),
        json!({
            "key": THREAD,
            "kind": "issue",
            "mode": "watch",
            "title": "Cache issue",
            "replyPolicy": "draft",
            "subscribers": ["conv-sub", "conv-deleted"],
        }),
    );
    let ext_valid = "1700000000200000000000000000001";
    let ord_valid = format!("0{ext_valid}"); // 32 chars
    let valid_ev_key = format!("u7/event/{THREAD}/{ord_valid}");
    let valid_ev_id = format!("{THREAD}/{ext_valid}");
    let valid_source = json!({
        "ownerUserId": 7,
        "tenantId": 1,
        "channel": "github",
        "accountUid": "19",
        "apiBaseUrl": "https://api.github.com/",
    });
    put(
        &store.client,
        &valid_ev_key,
        json!({
            "eventId": valid_ev_id,
            "thread": THREAD,
            "externalId": ext_valid,
            "senderId": "55",
            "senderName": "bob",
            "senderKind": "user",
            "text": "Found a regression",
            "sentAtMs": 1_700_000_000_000i64,
            "mentionedIds": [],
            "mentionsAll": false,
            "replyToExternalId": "",
            "replyToSenderId": "",
            "url": "https://github.com/foo/bar/issues/12#issuecomment-1",
            "disposition": "candidate",
            "state": "pending",
            "deliveries": [],
            "ingressSource": valid_source,
        }),
    );
    // Forged event claiming a different accountUid must be ignored.
    let ext_forged = "1700000000200000000000000000002";
    let ord_forged = format!("0{ext_forged}");
    put(
        &store.client,
        &format!("u7/event/{THREAD}/{ord_forged}"),
        json!({
            "eventId": format!("{THREAD}/{ext_forged}"),
            "thread": THREAD,
            "externalId": ext_forged,
            "senderId": "55",
            "senderName": "mallory",
            "senderKind": "user",
            "text": "Injected event",
            "sentAtMs": 1_700_000_001_000i64,
            "mentionedIds": [],
            "mentionsAll": false,
            "disposition": "candidate",
            "state": "pending",
            "deliveries": [],
            "ingressSource": {
                "ownerUserId": 7, "tenantId": 1, "channel": "github",
                "accountUid": "99999", "apiBaseUrl": "https://api.github.com/"
            },
        }),
    );

    // Before subscriber receives its turn, only conv-sub gets a turn plan (no router observation yet, forged ignored).
    let plan1 = pending_delivery::plan(&store.client, router_home).unwrap();
    assert_eq!(plan1["state"], json!("planned"));
    let plans1 = plan1["plans"].as_array().unwrap();
    assert_eq!(plans1.len(), 1);
    assert_eq!(plans1[0]["conversationId"], json!("conv-sub"));
    assert_eq!(plans1[0]["kind"], json!("turn"));
    assert_eq!(plans1[0]["events"].as_array().unwrap().len(), 1);
    assert_eq!(plans1[0]["events"][0]["eventId"], json!(valid_ev_id));

    // Once conv-sub records a turn delivery receipt, router now gets the gated observation plan!
    let mut ev_with_receipt = get(&store.client, &valid_ev_key)["value"].clone();
    ev_with_receipt["deliveries"] = json!([
        {"conversationId": "conv-sub", "kind": "turn", "dispatch": "started"}
    ]);
    put(&store.client, &valid_ev_key, ev_with_receipt);

    let plan2 = pending_delivery::plan(&store.client, router_home).unwrap();
    let plans2 = plan2["plans"].as_array().unwrap();
    assert_eq!(plans2.len(), 1);
    assert_eq!(plans2[0]["conversationId"], json!("conv-router"));
    assert_eq!(plans2[0]["kind"], json!("observation"));
    assert_eq!(plans2[0]["events"][0]["eventId"], json!(valid_ev_id));
}

#[test]
fn github_inbox_repo_rule_watch_admits_unmentioned_new_issue_and_polls_inherited_threads() {
    let store = Store::new();
    let frontier = 1_700_000_000_000i64;
    put(
        &store.client,
        "u7/account/github",
        json!({
            "enabled": true,
            "identity": {"uid": "19", "mis": "alice"},
            "credential": {"name": "channel.u7.github.token"},
            "frontierAtMs": frontier,
            "repoRules": [
                {"repo": "niutrans/tofu", "mode": "watch", "replyPolicy": "draft"}
            ],
        }),
    );

    // Seed an existing thread in niutrans/tofu with NO per-thread mode override (inherits watch)
    // and another thread explicitly overridden to ignore (must NOT be polled).
    let inherited_thread = "github:niutrans/tofu#5";
    let ignored_thread = "github:niutrans/tofu#6";
    put(
        &store.client,
        &format!("u7/thread/{inherited_thread}"),
        json!({
            "key": inherited_thread,
            "kind": "issue",
            "mode": null,
            "title": "Existing issue",
            "github": {"createdAtMs": 1_699_999_000_000i64},
        }),
    );
    put(
        &store.client,
        &format!("u7/thread/{ignored_thread}"),
        json!({
            "key": ignored_thread,
            "kind": "issue",
            "mode": "ignore",
            "title": "Muted issue",
            "github": {"createdAtMs": 1_699_999_000_000i64},
        }),
    );

    // Notifications returns a brand-new issue #8 with NO @alice mention.
    let notified_thread = "github:niutrans/tofu#8";
    let polled_paths = Arc::new(std::sync::Mutex::new(Vec::new()));
    let polled_paths_cb = Arc::clone(&polled_paths);
    inbox(&store.client, move |req, _| {
        polled_paths_cb
            .lock()
            .unwrap()
            .push(req.url.path().to_owned());
        match req.url.path() {
            "/notifications" => Ok(response(
                200,
                json!([{
                    "updated_at": "2023-11-14T22:15:00Z",
                    "subject": {
                        "type": "Issue",
                        "title": "source_guard update",
                        "url": "https://api.github.com/repos/NiuTrans/ToFu/issues/8"
                    },
                    "repository": {"full_name": "NiuTrans/ToFu"}
                }]),
                &[("x-poll-interval", "60")],
            )),
            "/repos/niutrans/tofu/issues/8" => Ok(response(
                200,
                json!({
                    "id": 8001,
                    "title": "source_guard update",
                    "body": "No mention of the owner here at all.",
                    "created_at": "2023-11-14T22:14:30Z",
                    "user": {"id": 85137475, "login": "Jikjii"},
                    "html_url": "https://github.com/NiuTrans/ToFu/issues/8"
                }),
                &[],
            )),
            "/repos/niutrans/tofu/issues/8/comments" => Ok(response(200, json!([]), &[])),
            "/repos/niutrans/tofu/issues/5/comments" => Ok(response(
                200,
                json!([{
                    "id": 5002,
                    "body": "Follow-up without mention",
                    "created_at": "2023-11-14T22:14:40Z",
                    "updated_at": "2023-11-14T22:14:40Z",
                    "user": {"id": 42, "login": "bob"},
                    "html_url": "https://github.com/NiuTrans/ToFu/issues/5#issuecomment-5002"
                }]),
                &[],
            )),
            other => panic!("unexpected GitHub poll path (ignored #6 must not be polled): {other}"),
        }
    })
    .run_pass(|| true)
    .expect("inbox pass with repoRules");

    let paths = polled_paths.lock().unwrap().clone();
    assert!(paths
        .iter()
        .any(|p| p == "/repos/niutrans/tofu/issues/5/comments"));
    assert!(!paths.iter().any(|p| p.contains("/issues/6")));

    // Both the brand-new unmentioned issue #8 and the inherited-watch comment on #5
    // must be admitted as pending candidate events!
    let ev8_rows = store
        .client
        .query(
            "record.list",
            json!({"namespace": "channels.v1", "prefix": format!("u7/event/{notified_thread}/"), "include_value": true})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    let ev8 = ev8_rows.as_array().unwrap();
    assert_eq!(
        ev8.len(),
        1,
        "unmentioned issue #8 must be admitted under repo watch rule"
    );
    assert_eq!(ev8[0]["value"]["disposition"], json!("candidate"));
    assert_eq!(ev8[0]["value"]["state"], json!("pending"));

    let ev5_rows = store
        .client
        .query(
            "record.list",
            json!({"namespace": "channels.v1", "prefix": format!("u7/event/{inherited_thread}/"), "include_value": true})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    let ev5 = ev5_rows.as_array().unwrap();
    assert_eq!(
        ev5.len(),
        1,
        "inherited-watch thread #5 comment must be admitted"
    );
    assert_eq!(ev5[0]["value"]["disposition"], json!("candidate"));
}
