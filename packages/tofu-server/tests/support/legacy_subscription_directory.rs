//! An unrelated host OAuth file cannot hide an owned directory or add a login.

use super::{knowledge_batch_upload::json_response, *};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{SystemTime, UNIX_EPOCH};

const CODEX_TOKEN: &str =
    "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC10ZXN0In19.fixture";
const ANTIGRAVITY_ACCOUNT: &str = "oa_11111111111111111111111111111111";
const DIRECTORY: &str = "/api/v4/oauth/subscriptions";

#[test]
fn sqlite_subscription_directory_survives_unrelated_legacy_files() {
    let root = scratch("sqlite-legacy-subscription-directory");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify(root, connection, |document| {
        sidecar.seed(
            "model_routing.commit",
            document,
            "legacy-directory-owned-routing",
        )
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_subscription_directory_survives_unrelated_legacy_files() {
    let root = scratch("tofudb-legacy-subscription-directory");
    let authority = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(root, connection, |document| {
        client
            .command(
                "model_routing.commit",
                document.as_object(),
                Some("legacy-directory-owned-routing"),
                None,
            )
            .unwrap()
    });
}

fn write_fixture(path: &Path, record: Value) {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(record.to_string().as_bytes()).unwrap();
}

fn subscription<'a>(directory: &'a Value, provider: &str) -> &'a Value {
    directory["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["provider"] == provider)
        .unwrap()
}

fn verify(root: PathBuf, connection: Value, seed: impl FnOnce(Value) -> Value) {
    let expires = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 1800;
    let oauth = root.join("data/config/oauth");
    std::fs::create_dir_all(&oauth).unwrap();
    write_fixture(
        &oauth.join("codex.json"),
        json!({
            "account_id":"acct-test", "email":"personal@example.invalid",
            "access_token":CODEX_TOKEN, "expire":expires,
        }),
    );
    let mut routing = paper_podcast_reads::routing(SocketAddr::from(([127, 0, 0, 1], 9)), false, 1);
    routing["document"]["subscription_accounts"] = json!([{
        "provider":"antigravity", "account_id":ANTIGRAVITY_ACCOUNT,
        "subject_fingerprint":"a".repeat(64), "method":"local_cli", "alias":"",
        "expires_at":expires, "is_default":true, "secret_reference":"", "credential_id":"",
    }]);
    assert_eq!(seed(routing)["revision"], 1);
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let read = || {
        let response = get(server.address, DIRECTORY);
        assert!(!response.contains(CODEX_TOKEN));
        assert!(!response.contains("opaque-legacy-fixture"));
        json_response(&response, 200)["data"].clone()
    };
    let baseline = read();
    assert_eq!(baseline["revision"], 1);
    assert_eq!(subscription(&baseline, "codex")["ready_account_count"], 1);
    assert_eq!(
        subscription(&baseline, "antigravity")["default_account_id"],
        ANTIGRAVITY_ACCOUNT
    );
    // Unrelated legacy files and empty OAuth token files must never alter the
    // subscription directory or leak secrets into responses.
    for (filename, content) in [
        (
            "unrelated-legacy.json",
            json!({"access_token":"opaque-legacy-fixture"}),
        ),
        ("claude.json", json!({})),
        ("kimi.json", json!({})),
    ] {
        let file = oauth.join(filename);
        write_fixture(&file, content);
        let directory = read();
        assert_eq!(directory, baseline);
        for provider in ["claude", "kimi"] {
            let account = subscription(&directory, provider);
            assert_eq!(account["connected"], false);
            assert_eq!(account["account_count"], 0);
            assert_eq!(account["ready_account_count"], 0);
        }
        let head = request(server.address, "HEAD", DIRECTORY);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
        std::fs::remove_file(file).unwrap();
    }
}
