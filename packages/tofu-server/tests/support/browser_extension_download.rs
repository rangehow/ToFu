//! Exercise the downloaded pairing credential against the real HTTP bridge.

use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const USER_KEY: &str = "tofu_live_browser_extension_fixture";
const ADMIN_KEY: &str = "tofu_admin_browser_extension_fixture";
const PATH: &str = "/api/browser/download?base=https%3A%2F%2Ftest%2Fproxy%2F15000";

#[test]
fn native_browser_extension_download_pairs_on_both_authorities() {
    for sqlite in [true, false] {
        check_download(sqlite);
    }
}

fn check_download(sqlite: bool) {
    let root = scratch("browser-extension-download");
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        let database = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("db")).unwrap(),
        ));
        authority_with_database(Some(database))
    });
    let authority = sidecar
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(native.as_ref())
        .unwrap();
    let credentials = [
        (
            "browser-download-user",
            "Browser download user",
            "tofu_live_",
            USER_KEY,
            "chat",
        ),
        (
            "browser-download-admin",
            "Browser download admin",
            "tofu_admin_",
            ADMIN_KEY,
            "admin",
        ),
    ];
    let connection = if let Some(sidecar) = &sidecar {
        for (id, name, prefix, token, scope) in credentials {
            sidecar.seed(
                "credential.create",
                json!({
                    "owner_user_id":1,"tenant_id":"","credential_id":id,
                    "name":name,"prefix":prefix,"scopes":[scope],
                    "secret_hash":format!("{:x}",Sha256::digest(token)),
                    "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
                }),
                id,
            );
        }
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":authority.port,"token":TOKEN,"ownerId":1})
    } else {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            authority.port,
            TOKEN.as_bytes(),
            1,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        for (id, name, prefix, token, scope) in credentials {
            let row = json!({
                "owner_user_id":1,"tenant_id":"","credential_id":id,
                "name":name,"prefix":prefix,"scopes":[scope],
                "secret_hash":format!("{:x}",Sha256::digest(token)),
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
            });
            client
                .command("credential.create", row.as_object(), Some(id), None)
                .unwrap();
        }
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1})
    };
    let resident = (cfg!(target_os = "linux") && !sqlite).then(|| {
        use tofu_core_rs::engine::resident::{
            ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
        };
        let data_dir = root.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
        handler.bind_browser(tofu_browser::bridge::BrowserBridge::new(
            data_dir.join("config"),
        ));
        let control =
            CommandControlServer::start("fixture-auth-source-browser", handler, None).unwrap();
        let endpoint = control.endpoint();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let ticks = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse::<u64>()
            .unwrap();
        std::fs::write(data_dir.join("execution-service.json"), json!({
            "format":"tofu.execution-service/v1","state":"ready","serviceId":endpoint.service_id,
            "commandControl":endpoint.to_json(),"pid":std::process::id(),"processStartTime":ticks,
        }).to_string()).unwrap();
        control
    });
    let server = start_server_at_connection(root.clone(), connection, |workdir, command| {
        command
            .current_dir(workdir)
            .env("TOFU_PROJECT_PATH", workdir)
            .env("TOFU_AUTH_MODE", "private")
            .env_remove("TOFU_PROCESS_ROLE");
        if resident.is_some() {
            command.env("TOFU_PROCESS_ROLE", "api");
        }
    });
    let request =
        |method, path, key| request_with_body_bytes(server.address, method, path, key, "");
    let provisioned = || {
        authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, value)| op == "credential.create" && value["name"] == "browser-extension")
            .map(|(_, value)| value.clone())
            .collect::<Vec<_>>()
    };
    assert_status(&request("GET", PATH, None), 401);
    assert_status(&request("GET", PATH, Some(USER_KEY)), 404);

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../browser_extension");
    let extension = root.join("browser_extension");
    std::fs::create_dir_all(extension.join("worker")).unwrap();
    for directory in ["", "worker"] {
        for entry in std::fs::read_dir(source.join(directory)).unwrap() {
            let entry = entry.unwrap();
            let src = entry.path();
            if src
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| matches!(ext, "html" | "js" | "json" | "png"))
            {
                std::fs::copy(src, extension.join(directory).join(entry.file_name())).unwrap();
            }
        }
    }
    assert_status(
        &request(
            "GET",
            "/api/browser/download?base=https%3A%2F%2Felsewhere.invalid",
            Some(USER_KEY),
        ),
        400,
    );
    let head = request("HEAD", PATH, Some(USER_KEY));
    assert_status(&head, 200);
    assert!(response_parts(&head).1.is_empty());
    assert!(provisioned().is_empty());
    std::fs::write(
        extension.join("bridge_preseed.json"),
        b"do not ship local state",
    )
    .unwrap();

    let package = request("GET", PATH, Some(USER_KEY));
    if !response_parts(&package).0.starts_with("HTTP/1.1 200 ") {
        let problem: Value = serde_json::from_slice(response_parts(&package).1).unwrap_or_default();
        panic!(
            "Package request failed on SQLite={sqlite} with kind {:?}. Storage saw {} mint requests.",
            problem["error"].as_str(),
            provisioned().len(),
        );
    }
    assert_status(&package, 200);
    let (headers, archive) = response_parts(&package);
    assert!(headers.contains("content-type: application/zip"));
    assert!(headers.contains("cache-control: no-store"));
    assert!(!archive
        .windows(b"do not ship local state".len())
        .any(|w| w == b"do not ship local state"));
    let preseed_name = b"tofu-browser-extension/bridge_preseed.json";
    let start = archive
        .windows(preseed_name.len())
        .position(|name| name == preseed_name)
        .unwrap();
    assert_eq!(&archive[start - 30..start - 26], b"PK\x03\x04");
    let size = u32::from_le_bytes(archive[start - 12..start - 8].try_into().unwrap()) as usize;
    let data = start + preseed_name.len();
    let preseed: Value = serde_json::from_slice(&archive[data..data + size]).unwrap();
    assert_eq!(preseed["serverUrl"], "https://test/proxy/15000");
    let secret = preseed["bridgeSecret"].as_str().unwrap();
    let rows = provisioned();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["owner_user_id"], 1);
    assert_eq!(rows[0]["tenant_id"], "");
    assert_eq!(rows[0]["scopes"], json!(["agents:bridge"]));
    assert!(rows[0]["secret_hash"] == format!("{:x}", Sha256::digest(secret)));

    let poll = bridge_poll(server.address, secret, json!([]));
    if !response_parts(&poll).0.starts_with("HTTP/1.1 200 ") {
        let problem: Value = serde_json::from_slice(response_parts(&poll).1).unwrap_or_default();
        panic!(
            "First poll failed on SQLite={sqlite} with kind {:?}",
            problem["error"].as_str()
        );
    }
    let (_, body) = response_parts(&poll);
    assert_eq!(
        serde_json::from_slice::<Value>(body).unwrap()["client_id"],
        "downloaded-extension"
    );
    assert_status(&request("GET", PATH, Some(secret)), 403);
    assert_eq!(provisioned().len(), 1);

    let config = server.data_dir.join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("auth_sources.json"),
        json!({
            "version":1,"sources":[{"domain":"fixture.invalid","fields":[
                {"name":"sid","importance":"required"},
                {"name":"missing","importance":"required"},
                {"name":"recommendation","importance":"recommended"}
            ]}]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        config.join("browser_access.json"),
        json!({
            "users":{"1":{"read_denied_domains":["blocked.fixture.invalid"],"write_grants":[]}}
        })
        .to_string(),
    )
    .unwrap();
    let live_path =
        "/api/v4/auth-sources/fixture.invalid/live-session?clientId=downloaded-extension&refresh=1";
    assert_status(&request("GET", live_path, Some(USER_KEY)), 403);
    thread::scope(|scope| {
        let pending = scope.spawn(|| request("GET", live_path, Some(ADMIN_KEY)));
        let poll = bridge_poll(server.address, secret, json!([]));
        assert_status(&poll, 200);
        let envelope: Value = serde_json::from_slice(response_parts(&poll).1).unwrap();
        let command = &envelope["commands"][0];
        assert_eq!(command["type"], "cookie_presence");
        assert_eq!(
            command["params"],
            json!({
                "domain":"fixture.invalid","names":["sid","missing","recommendation"]
            })
        );
        let result = json!([{
            "id":command["id"],"error":null,"result":[
                {"domain":"www.fixture.invalid","name":"sid"},
                {"domain":"elsewhere.invalid","name":"missing"},
                {"domain":"blocked.fixture.invalid","name":"recommendation"}
            ]
        }]);
        let address = server.address;
        let receipt = scope.spawn(move || bridge_poll(address, secret, result));
        let reply = pending.join().unwrap();
        assert_status(&reply, 200);
        let live: Value = serde_json::from_slice(response_parts(&reply).1).unwrap();
        assert_eq!(
            live["data"],
            json!({
                "extension":true,"live_session":true,"matched":["sid"],"missing_required":["missing"]
            })
        );
        assert_status(&receipt.join().unwrap(), 200);
    });
}

fn bridge_poll(address: SocketAddr, secret: &str, results: Value) -> Vec<u8> {
    let body = json!({
        "protocolVersion":tofu_browser::protocol::PROTOCOL_VERSION,
        "clientId":"downloaded-extension", "profile":"test",
        "results":results, "capabilities":["cookie_presence"],
    })
    .to_string();
    let mut stream = TcpStream::connect_timeout(&address, HTTP_RESPONSE_TIMEOUT).unwrap();
    stream
        .set_read_timeout(Some(
            HTTP_RESPONSE_TIMEOUT + tofu_browser::bridge::POLL_WAIT,
        ))
        .unwrap();
    write!(
        stream,
        "POST /api/browser/poll HTTP/1.1\r\nHost: test\r\nX-Bridge-Secret: {secret}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    reply
}

fn assert_status(response: &[u8], status: u16) {
    let (headers, _) = response_parts(response);
    let line = headers.lines().next().unwrap();
    assert_eq!(
        line.split_whitespace().nth(1),
        Some(status.to_string().as_str()),
        "{line}"
    );
}

fn response_parts(response: &[u8]) -> (&str, &[u8]) {
    let index = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    (
        std::str::from_utf8(&response[..index]).unwrap(),
        &response[index + 4..],
    )
}
