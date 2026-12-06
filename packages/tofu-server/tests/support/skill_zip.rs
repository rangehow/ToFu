//! Install a safe local archive and read its persisted package through the public API.
use super::knowledge_batch_upload::{json_response, multipart};
use super::*;
use base64::prelude::*;

const INSTALL: &str = "/api/v4/skills/install";
const LIST: &str = "/api/v4/skills?scope=global";

#[cfg(target_os = "linux")]
#[test]
fn sqlite_skill_zip_installs_to_the_owner_global_store() {
    let root = scratch("skill-zip-sqlite");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    check(
        root,
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_skill_zip_installs_to_the_owner_global_store() {
    let root = scratch("skill-zip-tofudb");
    let daemon = start_native_authority_for_owner(&root, 1, false);
    let (connection, _) = super::swarm_dispatch::connect(&root, &daemon);
    check(root, connection);
}

fn check(root: PathBuf, connection: Value) {
    // A single stored SKILL.md with the literal text asserted below.
    let archive = BASE64_STANDARD.decode("UEsDBAoAAAAAAAAAIVBIbQ6fbwAAAG8AAAAIAAAAU0tJTEwubWQtLS0KbmFtZTogTmF0aXZlIEFyY2hpdmUgRml4dHVyZQpkZXNjcmlwdGlvbjogQmVuaWduIGxvY2FsIGFyY2hpdmUuCi0tLQpGaXh0dXJlIGluc3RydWN0aW9ucyBhcmUga2VwdCBhcyB0ZXh0LgpQSwECHgMKAAAAAAAAACFQSG0On28AAABvAAAACAAAAAAAAAAAAAAAtIEAAAAAU0tJTEwubWRQSwUGAAAAAAEAAQA2AAAAlQAAAAAA").unwrap();
    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, cmd| {
            cmd.env("TOFU_DEPLOYMENT_MODE", "personal");
        })
    };
    let server = start();
    let install = || multipart(&server, INSTALL, &[("file", "fixture.zip", &archive)]);
    let placed = json_response(&install(), 201);
    let memory = &placed["data"]["memory"];
    let id = memory["id"].as_str().unwrap();
    assert_eq!(memory["name"], "Native Archive Fixture");
    assert_eq!(memory["scope"], "global");
    assert!(memory.get("filepath").is_none());
    assert!(memory.get("package_dir").is_none());
    assert_eq!(placed["data"]["replaced"], false);
    assert_eq!(placed["data"]["install_hints"], json!([]));
    let owner_store = root.join("data/skills/users/1");
    let instructions = owner_store.join(id).join("SKILL.md");
    assert!(std::fs::read_to_string(instructions)
        .unwrap()
        .contains("Fixture instructions are kept as text."));
    let overwrite = multipart(
        &server,
        INSTALL,
        &[
            ("file", "fixture.zip", &archive),
            ("overwrite", "", b"true"),
        ],
    );
    assert_eq!(
        json_response(&overwrite, 409)["code"],
        "skill_install_requires_package_workflow"
    );
    assert_eq!(std::fs::read_dir(&owner_store).unwrap().count(), 2);
    let duplicate = json_response(&install(), 201);
    assert_eq!(duplicate["data"]["memory"]["id"], format!("{id}_2"));
    assert_eq!(duplicate["data"]["replaced"], false);
    assert!(std::fs::read_dir(&owner_store).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".stage-")
    }));

    drop(server);
    let server = start();
    let list = json_response(&get(server.address, LIST), 200);
    let entries = list["data"]["skills"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|entry| entry["id"] == id));
}
