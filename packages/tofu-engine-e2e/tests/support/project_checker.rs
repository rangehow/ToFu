//! Registered checker versions run as real processes and persist their receipts.

use super::*;

#[test]
fn project_checker_runs_the_exact_owned_version_and_records_the_outcome() {
    for sqlite in [false, true] {
        let root = unique_test_dir("native-project-checker");
        let project = root.join("project");
        fs::create_dir(&project).unwrap();
        let storage = root.join("storage.json");
        let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
        let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
        let client = if let Some(db) = &db {
            db.write_storage_config(&storage);
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        let token = "tofu_live_native_checker_fixture";
        let credential = json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"project-checker","name":"integration",
            "scopes":["chat"],"prefix":"tofu_live_","rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,
            "secret_hash":format!("{:x}",sha2::Sha256::digest(token)),
        });
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(
                &sidecar.backend,
                "credential.create",
                "project-checker-credential",
                credential,
            );
        } else {
            client
                .command(
                    "credential.create",
                    credential.as_object(),
                    Some("project-checker-credential"),
                    None,
                )
                .unwrap();
        }
        let http = ComposedHttp::start(&root, &storage);
        let register =
            |version, args: Value, cwd, timeout| {
                http.request(
            "POST", "/api/v4/project/brain/checkers/register", token, Some(json!({"path":project,
                "definition":{"checkerId":"fixture","version":version,"label":"Fixture checker",
                    "argv":args,"cwd":cwd,"pathGlobs":["*"],"timeoutMs":timeout,"enabled":true}
            })), 200,
        )
            };
        register(
            1,
            json!(["printf", "%s", "literal $TOFU_CHECKER_COPY"]),
            ".",
            5000,
        );
        register(2, json!(["sleep", "1"]), ".", 100);
        register(3, json!(["printf", "cannot execute"]), "..", 5000);
        let read = || {
            client
                .query(
                    "project_brain.get",
                    json!({"owner_user_id":OWNER_ID,"project_key":project}).as_object(),
                    None,
                    None,
                )
                .unwrap()
        };
        let initial = read()["headSequence"].as_u64().unwrap();
        let run = |version, status| {
            http.request("POST", "/api/v4/project/brain/checkers/run", token,
            Some(json!({"path":project,"checkerId":"fixture","version":version,"workId":"manual-work"})), status)
        };
        let passed = run(1, 200)["data"]["result"].clone();
        assert_eq!(passed["checkerRef"], json!({"id":"fixture","version":1}));
        assert_eq!(passed["ok"], true);
        assert_eq!(passed["output"], "literal $TOFU_CHECKER_COPY");
        assert_eq!(passed["workId"], "manual-work");
        let expired = run(2, 200)["data"]["result"].clone();
        assert_eq!(expired["ok"], false);
        assert_eq!(expired["timedOut"], true);
        assert!(expired["exitCode"].is_null());
        let escaped = run(3, 200)["data"]["result"].clone();
        assert_eq!(escaped["ok"], false);
        assert_eq!(escaped["output"], "");
        assert!(escaped["summary"]
            .as_str()
            .unwrap()
            .contains("inside the project"));
        run(4, 400);
        let persisted = read();
        assert_eq!(persisted["headSequence"], initial + 3);
        assert!(persisted["narratives"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"]
                .as_str()
                .is_some_and(|text| text.contains("checker timed out"))));
        drop(http);
        drop(client);
        drop(sidecar);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }
}
