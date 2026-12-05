//! Exercise the owner browser's CLI installation boundary against real storage.
use super::{knowledge_batch_upload::json_response, *};
use std::os::unix::fs::PermissionsExt;

#[test]
fn sqlite_antigravity_install_recognizes_existing_cli() {
    verify_existing_cli(true);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_antigravity_install_recognizes_existing_cli() {
    verify_existing_cli(false);
}

fn verify_existing_cli(sqlite: bool) {
    let root = scratch("antigravity-native-install");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let port = sql.as_ref().map_or_else(
        || native.as_ref().unwrap().address.port(),
        |sql| sql.authority.port,
    );
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    if sqlite {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["tenantId"] = json!(1);
    }
    let tools = root.join("bin");
    std::fs::create_dir_all(&tools).unwrap();
    let executable = tools.join("agy");
    let bytes = b"already installed fixture";
    std::fs::write(&executable, bytes).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let system_path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&system_path)))
            .unwrap();
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("PATH", path);
    });
    let request = |origin: &str, body: &str, status| {
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        write!(
            socket,
            "POST /api/v4/oauth/antigravity/install HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            server.address,
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        json_response(&response, status)
    };
    let origin = format!("http://{}", server.address);
    request("http://foreign.invalid", "", 401);
    request("", "", 403);
    request(&origin, "{}", 400);
    for _ in 0..2 {
        assert_eq!(
            request(&origin, "", 200)["data"],
            json!({"provider":"antigravity","status":"already","executable":executable})
        );
    }
    assert_eq!(std::fs::read(&executable).unwrap(), bytes);
}
