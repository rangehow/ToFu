#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const STORAGE_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER: u64 = 7;
const ITEM: &str = "ob0123456789abcdef0123456789abcdef";
const THREAD: &str = "github:foo/bar#12";
const TEXT: &str = "[Tofu 代发] approved fixture";

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Storage {
    lease: Option<UnixStream>,
    daemon: Option<std::thread::JoinHandle<()>>,
    client: Arc<StorageV2Client>,
}

impl Storage {
    fn start(directory: &Path) -> Self {
        let database = directory.join("db");
        drop(Engine::initialize(&database).unwrap());
        let config =
            DaemonConfig::new(&database, OWNER, Some(1), &mut STORAGE_SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let daemon = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let ready: Value = serde_json::from_str(&line).unwrap();
        let port = ready["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                STORAGE_SECRET,
                OWNER,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let config = json!({
            "host": "127.0.0.1", "port": port, "owner_user_id": OWNER, "tenant_id": 1,
            "token": std::str::from_utf8(STORAGE_SECRET).unwrap()
        });
        std::fs::write(directory.join("storage.json"), config.to_string()).unwrap();
        Self {
            lease: Some(lease),
            daemon: Some(daemon),
            client,
        }
    }

    fn put(&self, key: &str, value: Value) {
        let payload = json!({"namespace": "channels.v1", "key": key, "value": value});
        self.client
            .command("record.put", payload.as_object(), None, None)
            .unwrap();
    }

    fn get(&self, key: &str) -> Value {
        let payload = json!({"namespace": "channels.v1", "key": key});
        self.client
            .query("record.get", payload.as_object(), None, None)
            .unwrap()
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.lease.take();
        self.daemon.take().unwrap().join().unwrap();
    }
}

enum Fixture {
    Outbox,
    OutboxRecovery,
    Probe,
    Inbox,
}

fn https_fixture(directory: &Path, fixture: Fixture) -> (Process, u64) {
    let key = directory.join("tls-key.pem");
    let cert = directory.join("tls-cert.pem");
    let ca = directory.join("tls-ca.pem");
    let ca_key = directory.join("tls-ca-key.pem");
    let csr = directory.join("tls-request.pem");
    let extensions = directory.join("tls-ext.cnf");
    std::fs::write(&extensions, "basicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n").unwrap();
    fn run(command: &mut Command) {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "could not create local TLS fixture certificate"
        );
    }
    run(Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=ToFu GitHub test CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-keyout",
        ])
        .arg(&ca_key)
        .arg("-out")
        .arg(&ca));
    run(Command::new("openssl")
        .args([
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=127.0.0.1",
            "-keyout",
        ])
        .arg(&key)
        .arg("-out")
        .arg(&csr));
    run(Command::new("openssl")
        .args(["x509", "-req", "-in"])
        .arg(&csr)
        .arg("-CA")
        .arg(&ca)
        .arg("-CAkey")
        .arg(&ca_key)
        .args(["-CAcreateserial", "-days", "1", "-out"])
        .arg(&cert)
        .arg("-extfile")
        .arg(&extensions));
    let recovers_outbox = matches!(fixture, Fixture::OutboxRecovery);
    let program = match fixture {
        Fixture::Probe => {
            r#"import https from 'node:https';
import {readFileSync} from 'node:fs';
const requests = [];
const server = https.createServer({
  key: readFileSync(process.argv[1]), cert: readFileSync(process.argv[2]),
}, (req, res) => {
  const token = req.headers.authorization;
  requests.push(req.url);
  if (req.method !== 'GET' || req.headers['x-github-api-version'] !== '2022-11-28') {
    process.exitCode = 2;
    return res.writeHead(403).end();
  }
  if (token === 'Bearer fixture-invalid-token') return res.writeHead(401).end();
  if (token === 'Bearer fixture-redirect-token') {
    return res.writeHead(302, {location: 'https://localhost:' + server.address().port + '/unexpected'}).end();
  }
  if (token !== 'Bearer fixture-probe-token') {
    process.exitCode = 3;
    return res.writeHead(401).end();
  }
  if (req.url === '/user') {
    return res.writeHead(200, {'content-type':'application/json'}).end(JSON.stringify({
      id:19, login:'local-owner', name:'Local Owner',
    }));
  }
  if (req.url === '/notifications?per_page=1') {
    return res.writeHead(200, {'x-poll-interval':'30'}).end('[]');
  }
  process.exitCode = 4;
  return res.writeHead(404).end();
});
server.listen(0,'127.0.0.1', () => process.stdout.write(JSON.stringify({port:server.address().port}) + '\n'));
process.stdin.once('end', () => {
  if (JSON.stringify(requests) !== '["/user","/notifications?per_page=1","/user","/user"]') process.exitCode = 5;
  server.close();
});
process.stdin.resume();
"#
        }
        Fixture::Outbox | Fixture::OutboxRecovery => {
            r#"

import https from 'node:https';
import {existsSync, readFileSync, writeFileSync} from 'node:fs';
const directory = process.argv[3];
const recover = process.argv[4] === 'recover';
const item = 'ob0123456789abcdef0123456789abcdef';
const bodyFor = marker => '[Tofu 代发] approved fixture\n\n<!-- tofuOutbox:' + marker + ' -->';
const delivered = {id:321, created_at:'2025-01-02T00:00:00Z', user:{id:19}, body:bodyFor(item)};
const wrongOwner = {...delivered, id:901, user:{id:23}};
const wrongMarker = {...delivered, id:902, body:bodyFor('ob11111111111111111111111111111111')};
const comments = '/repos/foo/bar/issues/12/comments';
let posted = 0, history = 0;
const server = https.createServer({
  key: readFileSync(process.argv[1]), cert: readFileSync(process.argv[2]),
}, (req, res) => {
  if (req.headers.authorization !== 'Bearer native-mock-github-token-one' ||
    req.headers['x-github-api-version'] !== '2022-11-28') {
    process.exitCode = 2;
    return res.writeHead(403).end();
  }
  if (recover && req.method === 'GET' && req.url === comments + '?per_page=100') {
    ++history;
    const witnesses = [wrongOwner, wrongMarker];
    if (existsSync(directory + '/reveal-github-receipt')) witnesses.push(delivered);
    res.writeHead(200, {'content-type':'application/json'}).end(JSON.stringify(witnesses));
    writeFileSync(directory + '/github-history-read', String(history));
    return;
  }
  if (req.method !== 'POST' || req.url !== comments) {
    process.exitCode = 2;
    return res.writeHead(403).end();
  }
  let bytes = '';
  req.setEncoding('utf8');
  req.on('data', chunk => { bytes += chunk; });
  req.on('end', () => {
    const body = JSON.parse(bytes).body;
    if (++posted !== 1 || body !== bodyFor(item)) {
      process.exitCode = 3;
      res.writeHead(422).end();
      return;
    }
    res.writeHead(201, {'content-type':'application/json'}).end(
      JSON.stringify(recover ? wrongOwner : delivered),
    );
  });
});
server.listen(0,'127.0.0.1', () => process.stdout.write(JSON.stringify({port:server.address().port}) + '\n'));
process.stdin.once('end', () => {
  if (posted !== 1 || (recover && history < 2)) process.exitCode = 4;
  server.close();
});
process.stdin.resume();
"#
        }
        Fixture::Inbox => {
            r#"import https from 'node:https';
import {readFileSync, writeFileSync} from 'node:fs';
const inbox = process.argv[3] + '/inbox-held';
const since = 'Wed, 01 Jan 2025 00:00:00 GMT';
const lastModified = 'Thu, 02 Jan 2025 00:03:00 GMT';
let polls = 0, pages = 0, comments = 0, issue = 0;
const thread = {
  subject:{type:'Issue',url:'https://unused.example/repos/foo/bar/issues/12',title:'Fixture issue'},
  repository:{full_name:'foo/bar'}, updated_at:'2025-01-02T00:05:00Z',
};
const reply = {id:321,user:{id:91,login:'sender'},body:'@local-owner fixture',
  created_at:'2025-01-02T00:00:02Z',updated_at:'2025-01-02T00:00:03Z'};
const server = https.createServer({
  key: readFileSync(process.argv[1]), cert: readFileSync(process.argv[2]),
}, (req,res) => {
  const fail = () => { process.exitCode = 6; return res.writeHead(422).end(); };
  if (req.method !== 'GET' || req.headers.authorization !== 'Bearer native-mock-github-token-one') return fail();
  const url = new URL(req.url, 'https://127.0.0.1');
  if (url.pathname === '/notifications') {
    if (url.searchParams.get('page') === '2') {
      ++pages;
      return res.writeHead(200).end(JSON.stringify([thread]));
    }
    if (url.searchParams.get('all') !== 'true' || url.searchParams.get('per_page') !== '50') return fail();
    ++polls;
    if (req.headers['if-modified-since'] !== (polls === 1 ? since : lastModified)) return fail();
    if (polls === 6) { writeFileSync(inbox,'held'); return; }
    if (polls === 5) return res.writeHead(429, {'retry-after':'1'}).end('{}');
    if (polls === 3 || polls === 4) return res.writeHead(304, {'x-poll-interval':'1'}).end();
    const headers = {'x-poll-interval':'1','last-modified':lastModified};
    if (polls === 1) headers.link = '</notifications?page=2>; rel="next"';
    const updated = polls === 2 ? {...thread, updated_at:'2025-01-02T00:10:00Z'} : thread;
    return res.writeHead(200,headers).end(JSON.stringify([updated]));
  }
  if (url.pathname === '/repos/foo/bar/issues/12') {
    ++issue;
    return res.writeHead(200).end(JSON.stringify({
      id:200,user:{id:91,login:'sender'},title:'Fixture issue', created_at:'2025-01-01T00:00:00Z',
    }));
  }
  if (url.pathname === '/repos/foo/bar/issues/12/comments' && url.searchParams.get('per_page') === '100') {
    ++comments;
    if (polls === 2) return res.writeHead(500).end('{}');
    if (polls === 4) {
      if (req.headers['if-none-match'] !== '"comments"') return fail();
      return res.writeHead(304).end();
    }
    return res.writeHead(200, {'etag':'"comments"'}).end(JSON.stringify([reply]));
  }
  return fail();
});
server.listen(0,'127.0.0.1', () => process.stdout.write(JSON.stringify({port:server.address().port}) + '\n'));
process.stdin.once('end', () => {
  if (polls !== 6 || pages !== 1 || comments !== 4 || issue !== 1) process.exitCode = 7;
  server.close();
});
process.stdin.resume();
"#
        }
    };
    let mut process = Process(
        Command::new("node")
            .args(["--input-type=module", "--eval", program])
            .arg(&key)
            .arg(&cert)
            .arg(directory)
            .arg(if recovers_outbox { "recover" } else { "normal" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(process.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = serde_json::from_str::<Value>(&line).unwrap()["port"]
        .as_u64()
        .unwrap();
    (process, port)
}

fn write_local_github_vault(config: &Path) {
    std::fs::write(config.join("server_config.json"), "{}").unwrap();
    std::fs::write(
        config.join(".credentials_vault.key"),
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
    )
    .unwrap();
    std::fs::write(config.join("credentials_vault.json"), json!({
        "entries": {"channel.u7.github.token": {
            "ct": "gAAAAABlU_EAAAECAwQFBgcICQoLDA0OD5VMxsr9elVxDA1r_k9V1uVi9MmX_kyz2LHW8Y-3z-fROVNMSA0Yx-N6hDt_dB9SnPrt3tYEZRnCFIxTnnadml4="
        }}
    }).to_string()).unwrap();
}

#[test]
fn approved_outbox_item_is_posted_once_by_the_resident_child_and_keeps_its_receipt() {
    exercise_github_outbox(Fixture::Outbox);
}

#[test]
fn github_outbox_requires_an_owned_exact_receipt_before_consuming_its_active_item() {
    exercise_github_outbox(Fixture::OutboxRecovery);
}

fn exercise_github_outbox(fixture: Fixture) {
    let recovers = matches!(fixture, Fixture::OutboxRecovery);
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path();
    let (mut github, port) = https_fixture(config, fixture);
    let storage = Storage::start(config);
    write_local_github_vault(config);
    storage.put(
        "u7/account/github",
        json!({
            "enabled": true, "identity":{"uid":"19"},
            "credential":{"name":"channel.u7.github.token","managed":true},
            "apiBaseUrl": format!("https://127.0.0.1:{port}")
        }),
    );
    let item_key = format!("u7/outbox/{ITEM}");
    let old_key = format!("u7/outbox-active/{THREAD}/{:020}-{ITEM}", 0);
    let new_key = format!("u7/outbox-active/{THREAD}/{:020}-{ITEM}", 1);
    let mut draft = json!({"id":ITEM,"thread":THREAD,"state":"draft","queueSeq":0,"text":TEXT});
    storage.put(&item_key, draft.clone());
    storage.put(&old_key, json!({"itemId":ITEM}));
    storage.put(
        &format!("u7/thread/{THREAD}"),
        json!({"key":THREAD,"outboxSeq":0}),
    );

    let mut host = Process(
        Command::new(env!("CARGO_BIN_EXE_tofu-mcp-host"))
            .args(["--native-network-owner", "7", "--native-network-config"])
            .arg(config)
            .arg("--channel-storage-config")
            .arg(config.join("storage.json"))
            .env("SSL_CERT_FILE", config.join("tls-ca.pem"))
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = host.0.stdin.take().unwrap();
    let mut replies = BufReader::new(host.0.stdout.take().unwrap());
    let send_wake = |id, input: &mut std::process::ChildStdin, replies: &mut BufReader<_>| {
        writeln!(
            input,
            "{}",
            json!({"id":id,"method":"channel_outbox_wake","params":{"owner_user_id":OWNER}})
        )
        .unwrap();
        input.flush().unwrap();
        let mut reply = String::new();
        replies.read_line(&mut reply).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap(),
            json!({"id":id,"result":{"woken":true}})
        );
    };
    send_wake(1, &mut input, &mut replies);
    assert_eq!(storage.get(&item_key)["value"]["state"], "draft");

    draft["state"] = json!("queued");
    draft["queueSeq"] = json!(1);
    let approval = json!({
        "namespace":"channels.v1","user_id":OWNER,"channels_approval":{
            "item_id":ITEM,"item_version":1,"previous_queue_seq":0,"thread_version":1,
            "item":draft,"thread":{"key":THREAD,"outboxSeq":1}
        }
    });
    storage
        .client
        .command("record.put", approval.as_object(), None, None)
        .unwrap();
    send_wake(2, &mut input, &mut replies);
    send_wake(3, &mut input, &mut replies);
    if recovers {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let item = storage.get(&item_key);
            assert_ne!(
                item["value"]["state"], "sent",
                "Unowned POST receipt was accepted"
            );
            if item["value"]["state"] == "unknown" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Ambiguous POST did not remain recoverable"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(storage.get(&new_key)["value"]["itemId"], ITEM);
        send_wake(4, &mut input, &mut replies);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !config.join("github-history-read").exists() {
            assert!(
                Instant::now() < deadline,
                "Outbox did not query recovery history"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(storage.get(&item_key)["value"]["state"], "unknown");
        assert_eq!(storage.get(&new_key)["value"]["itemId"], ITEM);
        std::fs::write(config.join("reveal-github-receipt"), "").unwrap();
        send_wake(5, &mut input, &mut replies);
    }

    let due = Instant::now() + Duration::from_secs(10);
    loop {
        let row = storage.get(&item_key);
        if row["value"]["state"] == "sent" && storage.get(&new_key).is_null() {
            assert_eq!(
                row["value"]["externalId"],
                "1735776000200000000000000000321"
            );
            break;
        }
        assert!(
            Instant::now() < due,
            "local GitHub receipt did not settle: {:?}",
            row["value"]["state"]
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(storage.get(&old_key).is_null());
    send_wake(6, &mut input, &mut replies);
    drop(input);
    assert!(host.0.wait().unwrap().success());
    github.0.stdin.take();
    assert!(github.0.wait().unwrap().success());
}

#[test]
fn owner_bound_account_probe_checks_identity_scope_and_redirects_over_local_tls() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path();
    let (mut github, port) = https_fixture(config, Fixture::Probe);
    std::fs::write(config.join("server_config.json"), "{}").unwrap();
    let mut host = Process(
        Command::new(env!("CARGO_BIN_EXE_tofu-mcp-host"))
            .args(["--native-network-owner", "7", "--native-network-config"])
            .arg(config)
            .env("SSL_CERT_FILE", config.join("tls-ca.pem"))
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = host.0.stdin.take().unwrap();
    let mut replies = BufReader::new(host.0.stdout.take().unwrap());
    let mut probe = |id, owner, token: &str| {
        let plan = json!({
            "current":{}, "update":{"enabled":true, "apiBaseUrl":null}, "has_credential":true,
            "credential":{"name":"channel.u7.github.token.0123456789abcdef01234567","managed":true},
            "api_base":format!("https://127.0.0.1:{port}"), "moment_ms":123000,
        });
        writeln!(
            input,
            "{}",
            json!({
                "id":id, "method":"channel_github_account_probe",
                "params":{"owner_user_id":owner,"plan":plan,"token":token}
            })
        )
        .unwrap();
        input.flush().unwrap();
        let mut response = String::new();
        replies.read_line(&mut response).unwrap();
        assert!(!response.contains(token));
        serde_json::from_str::<Value>(&response).unwrap()
    };
    let verified = probe(1, OWNER, "fixture-probe-token");
    let account = &verified["result"]["account"];
    assert_eq!(account["enabled"], true);
    assert_eq!(account["status"]["state"], "starting");
    assert_eq!(
        account["identity"],
        json!({"uid":"19","mis":"local-owner","name":"Local Owner"})
    );
    assert_eq!(account["poll"]["intervalS"], 30);
    assert_eq!(
        account["credential"]["verifiedFingerprint"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(
        probe(2, OWNER, "fixture-invalid-token")["result"]["error"],
        "auth_failed"
    );
    assert_eq!(
        probe(3, OWNER, "fixture-redirect-token")["result"]["error"],
        "github_unavailable"
    );
    assert!(probe(4, OWNER + 1, "fixture-probe-token")["error"].is_object());
    drop(input);
    assert!(host.0.wait().unwrap().success());
    github.0.stdin.take();
    assert!(github.0.wait().unwrap().success());
}

#[test]
fn native_github_inbox_replays_without_duplicate_and_cancels_an_inflight_poll() {
    let directory = tempfile::tempdir().unwrap();
    use sha2::{Digest, Sha256};

    let config_path = directory.path().join("config");
    std::fs::create_dir(&config_path).unwrap();
    let config = config_path.as_path();
    let (mut github, port) = https_fixture(config, Fixture::Inbox);
    let storage = Storage::start(config);
    let router_home = directory.path().join("router").join(OWNER.to_string());
    std::fs::create_dir_all(&router_home).unwrap();
    let router_home = router_home
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let create = json!({"conv_id":"fixture-global-router","title":"Router fixture",
        "settings":{"projectPath":router_home}});
    storage
        .client
        .command("conversation.create", create.as_object(), None, None)
        .unwrap();
    let key = format!("{OWNER}:{:x}", Sha256::digest(&router_home));
    let binding = json!({"namespace":"project.coordination.binding.v1","key":key,
        "value":{"user_id":OWNER,"projectPath":router_home,"conversationId":"fixture-global-router"}});
    storage
        .client
        .command("record.put", binding.as_object(), None, None)
        .unwrap();
    write_local_github_vault(config);
    let account = "u7/account/github";
    let frontier = 1_735_776_000_000_i64;
    let advanced = 1_735_776_300_000_i64;
    storage.put(
        account,
        json!({
            "enabled":true, "identity":{"uid":"19","mis":"local-owner"},
            "credential":{"name":"channel.u7.github.token","managed":true},
            "frontierAtMs":frontier,
            "poll":{"lastModified":"Wed, 01 Jan 2025 00:00:00 GMT"},
            "apiBaseUrl":format!("https://127.0.0.1:{port}"),
        }),
    );
    storage.put(
        "u7/thread/github:foo/bar#12",
        json!({
            "key":"github:foo/bar#12","kind":"issue","title":"Fixture issue","mode":"watch",
        }),
    );
    let mut host = Process(
        Command::new(env!("CARGO_BIN_EXE_tofu-mcp-host"))
            .args(["--native-network-owner", "7", "--native-network-config"])
            .arg(config)
            .arg("--channel-storage-config")
            .arg(config.join("storage.json"))
            .env("SSL_CERT_FILE", config.join("tls-ca.pem"))
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let held = config.join("inbox-held");
    let timeout = Instant::now() + Duration::from_secs(15);
    while !held.exists() {
        assert!(
            Instant::now() < timeout,
            "notification poll did not reach the held request: {:?}",
            storage.get(account)
        );
        assert!(host.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(20));
    }
    let row = storage.get(account)["value"].clone();
    assert_eq!(row["frontierAtMs"], advanced);
    assert_eq!(row["poll"]["lastModified"], "Thu, 02 Jan 2025 00:03:00 GMT");
    let ext = "1735776002200000000000000000321";
    let order = tofu_channels_router::channels::model::order_key(ext).unwrap();
    let key = format!("u7/event/github:foo/bar#12/{order}");
    let event = storage.get(&key);
    assert_eq!(event["version"], 1);
    assert_eq!(event["value"]["state"], "pending");
    assert_eq!(event["value"]["disposition"], "candidate");
    assert_eq!(event["value"]["text"], "@local-owner fixture");
    assert_eq!(event["value"]["thread"], "github:foo/bar#12");
    assert_eq!(
        storage.get("u7/thread/github:foo/bar#12")["value"]["github"]["cursors"]["issueComments"],
        1_735_776_003_000_i64
    );

    let forged = "1735776003200000000000000000322";
    let forged_key = tofu_channels_router::channels::model::order_key(forged).unwrap();
    let mut forged_event = event["value"].clone();
    forged_event["eventId"] = json!(format!("github:foo/bar#12/{forged}"));
    forged_event["externalId"] = json!(forged);
    forged_event["ingressSource"]["tenantId"] = json!(2);
    forged_event["text"] = json!("other tenant evidence");
    storage.put(
        &format!("u7/event/github:foo/bar#12/{forged_key}"),
        forged_event,
    );
    let mut input = host.0.stdin.take().unwrap();
    let mut replies = BufReader::new(host.0.stdout.take().unwrap());
    let mut call_channel = |id, method: &str, params: Value| {
        writeln!(
            input,
            "{}",
            json!({"id":id,"method":method,"params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        replies.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    assert!(call_channel(
        1,
        "channel_pending_delivery_plan",
        json!({"owner_user_id":OWNER + 1})
    )["error"]
        .is_object());
    assert!(call_channel(
        2,
        "channel_pending_delivery_plan",
        json!({"owner_user_id":OWNER,"conversationId":"arbitrary"})
    )["error"]
        .is_object());
    let plan = call_channel(
        3,
        "channel_pending_delivery_plan",
        json!({"owner_user_id":OWNER}),
    );
    let plan = &plan["result"];
    assert_eq!(plan["state"], "planned");
    assert_eq!(plan["ownerUserId"], OWNER);
    assert_eq!(plan["tenantId"], 1);
    assert_eq!(plan["plans"].as_array().unwrap().len(), 1);
    let delivery = &plan["plans"][0];
    assert_eq!(delivery["kind"], "turn");
    assert_eq!(delivery["conversationId"], "fixture-global-router");
    assert_eq!(delivery["conversationRevision"], 0);
    let projection = &delivery["payload"]["projection"];
    assert_eq!(projection["origin"]["initiator"], "channel");
    assert_eq!(
        projection["origin"]["channel"]["eventIds"],
        json!([format!("github:foo/bar#12/{ext}")])
    );
    assert!(projection["content"]
        .as_str()
        .unwrap()
        .contains("@local-owner fixture"));
    assert_eq!(storage.get(&key)["value"]["state"], "pending");
    assert_eq!(storage.get(&key)["value"]["deliveries"], json!([]));
    let subscriber = "fixture-subscriber";
    let create = json!({"conv_id":subscriber,"title":"Subscriber fixture",
        "settings":{"projectPath":router_home}});
    storage
        .client
        .command("conversation.create", create.as_object(), None, None)
        .unwrap();
    let watched = "u7/thread/github:foo/bar#12";
    let thread = storage.get(watched);
    let mut updated = thread["value"].clone();
    updated["subscribers"] = json!([subscriber]);
    let update = json!({"namespace":"channels.v1","key":watched,
        "expected_version":thread["version"],"value":updated});
    storage
        .client
        .command("record.put", update.as_object(), None, None)
        .unwrap();
    let append = "channel_pending_observations_append";
    let owner = json!({"owner_user_id":OWNER});
    assert!(call_channel(4, append, json!({"owner_user_id":OWNER+1}))["error"].is_object());
    assert_eq!(
        call_channel(5, append, owner.clone())["result"]["observationReceipts"],
        0
    );
    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        OWNER as i64,
        &router_home,
        "fixture-global-router",
    );
    let mailbox_record = |suffix: &str| {
        let args = json!({"namespace":"project.conversation_messages.v1","key":format!("{mailbox}:{suffix}")});
        storage
            .client
            .query("record.get", args.as_object(), None, None)
            .unwrap()
    };
    assert!(mailbox_record("tickets").is_null());

    // Fixture for a subscriber's accepted, previously persisted Turn receipt.
    let current = storage.get(&key);
    let mut accepted = current["value"].clone();
    accepted["deliveries"] = json!([{"conversationId":subscriber,"kind":"turn",
        "disposition":"candidate","dispatch":"queued"}]);
    let receipt = json!({"namespace":"channels.v1","key":key,
        "expected_version":current["version"],"value":accepted});
    storage
        .client
        .command("record.put", receipt.as_object(), None, None)
        .unwrap();
    assert_eq!(
        call_channel(6, append, owner.clone())["result"]["observationReceipts"],
        1
    );
    assert_eq!(
        call_channel(7, append, owner)["result"]["observationReceipts"],
        0
    );
    assert_eq!(mailbox_record("tickets")["version"], 1);
    let reference = mailbox_record("arrival:1");
    let original = &reference["value"];
    assert_eq!(original["state"], "submitted");
    assert_eq!(original["kind"], "reference");
    assert_eq!(original["sender"], "fixture-global-router");
    assert!(original["content"]
        .as_str()
        .unwrap()
        .contains("delivered directly"));
    let message = original["id"].as_str().unwrap();
    assert_eq!(
        mailbox_record(&format!("message:{message}"))["value"]["ticket"],
        1
    );
    let proof = storage.get(&key)["value"].clone();
    assert_eq!(proof["state"], "pending");
    assert_eq!(proof["deliveries"].as_array().unwrap().len(), 2);
    assert_eq!(proof["deliveries"][1]["mailboxMessageId"], message);
    // Replay the window after a mailbox commit and before its channel receipt.
    let committed = storage.get(&key);
    let mut before_receipt = committed["value"].clone();
    before_receipt["deliveries"].as_array_mut().unwrap().pop();
    let replay = json!({"namespace":"channels.v1","key":key,
        "expected_version":committed["version"],"value":before_receipt});
    storage
        .client
        .command("record.put", replay.as_object(), None, None)
        .unwrap();
    assert_eq!(
        call_channel(8, append, json!({"owner_user_id":OWNER}))["result"]["observationReceipts"],
        1
    );
    assert_eq!(mailbox_record("tickets")["version"], 1);
    assert_eq!(
        storage.get(&key)["value"]["deliveries"][1]["mailboxMessageId"],
        message
    );
    let conv = json!({"conv_id":"fixture-global-router","derive_messages":false});
    assert_eq!(
        storage
            .client
            .query("conversation.get", conv.as_object(), None, None)
            .unwrap()["metadata"]["rev"],
        0
    );
    drop(input);
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(exited) = host.0.try_wait().unwrap() {
            assert!(exited.success());
            break;
        }
        assert!(
            Instant::now() < stop_deadline,
            "in-flight GitHub call did not stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(storage.get(account)["value"]["frontierAtMs"], advanced);
    github.0.stdin.take();
    assert!(github.0.wait().unwrap().success());
}
