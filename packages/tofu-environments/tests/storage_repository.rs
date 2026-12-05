#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;
use tofu_db::authority::AuthorityDatabase;
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_environments::repository::{Actor, OperationRepository};
use tofu_environments::storage_repository::StorageRepository;
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::server::Server;
use tofu_storage_client::contract::{
    environment_operations_manifest, ENVIRONMENT_GET, ENVIRONMENT_PUT,
};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageBackend, StorageV2Client};

const TOKEN: &str = "environment-repository-loopback-fixture-token";
const CREDENTIAL: &str = "fixture-credential-should-never-enter-a-checkpoint";
const OWNER: u64 = 41;
const OPERATION: &str = "approved-operation";

fn storage(
    backend: StorageBackend,
    port: u16,
    owner: u64,
    tenant: Option<u64>,
) -> Arc<StorageV2Client> {
    let mut config = ClientConfig::new("127.0.0.1", port, TOKEN.as_bytes(), owner, tenant);
    config.backend = backend;
    let client = Arc::new(StorageV2Client::new(config).unwrap());
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::build([(
        "fixture_secret",
        Some(CREDENTIAL),
    )])));
    client
}

fn initialize(root: &Path, client: Arc<StorageV2Client>, tenant: &str) -> Value {
    let repository = StorageRepository::register(client.clone()).unwrap();
    let actor = Actor::new(OWNER as i64, tenant.into(), root).unwrap();
    let other_owner = Actor::new(OWNER as i64 + 1, tenant.into(), root).unwrap();
    let other_tenant = Actor::new(OWNER as i64, "99999".into(), root).unwrap();
    for wrong_actor in [&other_owner, &other_tenant] {
        assert_eq!(
            repository
                .get(wrong_actor, OPERATION)
                .err()
                .unwrap()
                .code
                .as_deref(),
            Some("invalid_scope")
        );
        assert_eq!(
            repository
                .put(wrong_actor, OPERATION, 0, &json!({}))
                .err()
                .unwrap()
                .code
                .as_deref(),
            Some("invalid_scope")
        );
    }
    assert!(repository.durable());
    assert!(repository.get(&actor, OPERATION).unwrap().is_none());

    if client.backend() == StorageBackend::Sqlite {
        let other_client = storage(StorageBackend::Sqlite, client.endpoint().1, OWNER + 1, None);
        let key = actor.operation_key(OPERATION).unwrap();
        let query = json!({"key":key});
        let write = json!({"document":{"key":key,"value":{}},"expected_version":0});
        let rejected_read = other_client
            .query(ENVIRONMENT_GET, query.as_object(), None, None)
            .unwrap_err();
        let rejected_write = other_client
            .command(
                ENVIRONMENT_PUT,
                write.as_object(),
                Some("cross-owner-cas"),
                None,
            )
            .unwrap_err();
        assert_eq!(rejected_read.code, "database_forbidden");
        assert_eq!(rejected_write.code, "database_forbidden");

        let mut replacement = environment_operations_manifest().clone();
        replacement["version"] = json!(2);
        let redefinition = json!({"manifest":replacement});
        let rejected_manifest = other_client
            .command(
                "plugin.register",
                redefinition.as_object(),
                Some("changed-manifest"),
                None,
            )
            .unwrap_err();
        assert_eq!(rejected_manifest.code, "database_forbidden");
    }

    let rejected = repository
        .put(&actor, OPERATION, 0, &json!({"field":CREDENTIAL}))
        .err()
        .unwrap();
    assert_eq!(rejected.code.as_deref(), Some("repository_forbidden"));
    assert!(repository.get(&actor, OPERATION).unwrap().is_none());
    let value = json!({"phase":"claimed","spec":{"path":"src","target":"default"}});
    let barrier = Barrier::new(2);
    thread::scope(|workers| {
        let claim = || {
            barrier.wait();
            repository.put(&actor, OPERATION, 0, &value)
        };
        let left = workers.spawn(claim);
        let right = claim();
        let (left, right) = (left.join().unwrap(), right);
        let (written, duplicate) = match (left, right) {
            (Ok(written), Err(duplicate)) | (Err(duplicate), Ok(written)) => (written, duplicate),
            _ => panic!("exactly one simultaneous claim may succeed"),
        };
        assert_eq!(written.version, 1);
        assert_eq!(written.value, value);
        assert_eq!(duplicate.code.as_deref(), Some("conflict"));
    });
    value
}

fn reopened(root: &Path, client: Arc<StorageV2Client>, tenant: &str, value: Value) {
    let repository = StorageRepository::register(client).unwrap();
    let actor = Actor::new(OWNER as i64, tenant.into(), root).unwrap();
    let record = repository.get(&actor, OPERATION).unwrap().unwrap();
    assert_eq!(record.version, 1);
    assert_eq!(record.value, value);
    let next = json!({"phase":"settled"});
    assert_eq!(
        repository
            .put(&actor, OPERATION, record.version, &next)
            .unwrap()
            .version,
        2
    );
    assert_eq!(
        repository.get(&actor, OPERATION).unwrap().unwrap().value,
        next
    );
}

fn sqlite(root: &Path, test: impl FnOnce(u16)) {
    let backend = Arc::new(Backend::start(Config::for_data_dir(root.to_owned())).unwrap());
    let server = Server::new(backend.clone(), TOKEN.into(), false);
    let listener = Server::bind().unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = server.clone();
    let accept = thread::spawn(move || worker.serve(listener));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(port)));
    server.stop();
    let _ = TcpStream::connect(("127.0.0.1", port));
    accept.join().unwrap();
    backend.close();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn tofudb(root: &Path, test: impl FnOnce(u16)) {
    let mut secret = TOKEN.as_bytes().to_vec();
    let config = DaemonConfig::new(root, OWNER, Some(3), &mut secret).unwrap();
    let (lease, controlled) = UnixStream::pair().unwrap();
    let (ready, mut publish) = UnixStream::pair().unwrap();
    ready
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let worker = thread::spawn(move || serve_supervised(config, controlled, &mut publish));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let announcement: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(announcement["type"], "storage.ready", "{announcement}");
        test(announcement["port"].as_u64().unwrap().try_into().unwrap());
    }));
    drop(lease);
    let stopped = worker.join().unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    stopped.unwrap();
}

#[test]
fn sqlite_keeps_exact_claims_after_storage_restart() {
    let root = tempfile::tempdir().unwrap();
    let mut value = Value::Null;
    sqlite(root.path(), |port| {
        value = initialize(
            root.path(),
            storage(StorageBackend::Sqlite, port, OWNER, None),
            "",
        );
    });
    sqlite(root.path(), |port| {
        reopened(
            root.path(),
            storage(StorageBackend::Sqlite, port, OWNER, None),
            "",
            value,
        );
    });
}

#[test]
fn tofudb_keeps_exact_claims_after_storage_restart() {
    let root = tempfile::tempdir().unwrap();
    drop(AuthorityDatabase::initialize(root.path()).unwrap());
    let mut value = Value::Null;
    tofudb(root.path(), |port| {
        value = initialize(
            root.path(),
            storage(StorageBackend::TofuDb, port, OWNER, Some(3)),
            "3",
        );
    });
    tofudb(root.path(), |port| {
        reopened(
            root.path(),
            storage(StorageBackend::TofuDb, port, OWNER, Some(3)),
            "3",
            value,
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_docker_binding_uses_durable_plans_and_requires_an_explicit_approval() {
    use std::fs;
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::Instant;

    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let settings = root.path().join("settings");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&settings).unwrap();
    fs::write(project.join("input.txt"), b"owned fixture").unwrap();
    fs::write(settings.join("server_config.json"), b"{}").unwrap();
    let docker = root.path().join("docker-fixture");
    let image = format!("sha256:{}", "1".repeat(64));
    let catalog = json!({"ID":image,"Digest":image,"Repository":"base","Tag":"pinned"});
    fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
[ "$1" = "--host" ] && [ "$2" = "unix:///fixture/docker.sock" ] || exit 7
shift 2
case "$1:$2" in
  image:ls) printf '%s\n' '{}' ;;
  image:inspect) /bin/cat "$0.image-inspect.json" ;;
  build:*) printf '%s\n' built >> "$0.builds" ;;
  create:*) printf '%s\n' '0000000000000000000000000000000000000000000000000000000000000003' ;;
  start:*) : > "$0.started" ;;
  container:inspect)
    if [ -f "$0.started" ]; then
      /bin/cat "$0.container-running.json"
    else
      /bin/cat "$0.container-created.json"
    fi ;;
  *) exit 8 ;;
esac
"#,
            catalog
        ),
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();

    sqlite(root.path(), |port| {
        let storage_file = root.path().join("storage.json");
        fs::write(
            &storage_file,
            json!({
                "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
                "port":port,"owner_user_id":OWNER,"token":TOKEN,
            })
            .to_string(),
        )
        .unwrap();
        let binding_file = root.path().join("binding.json");
        fs::write(&binding_file, json!({
            "storage_connection_file":storage_file,"settings_dir":settings,"project_root":project,
            "docker":{"executable":docker,"socket":"/fixture/docker.sock",
                "operation_timeout_seconds":20,"output_bytes":4096,"context_bytes":4096,"context_files":10},
        }).to_string()).unwrap();
        let argument_file = root.path().join("arguments.json");
        let call = |name: &str, payload: Value, approve: Option<&str>| {
            fs::write(&argument_file, payload.to_string()).unwrap();
            let mut command = Command::new(env!("CARGO_BIN_EXE_tofu-environments-mcp"));
            command
                .arg(&binding_file)
                .args(["invoke", name])
                .arg(&argument_file);
            if let Some(hash) = approve {
                command.args(["--approve", hash]);
            }
            command.output().unwrap()
        };
        let accepted = |output: std::process::Output| {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        let catalog = accepted(call(
            "environment_catalog",
            json!({
                "provider":"docker","project":"demo","query":"",
            }),
            None,
        ));
        assert_eq!(catalog["images"][0]["reference"], "base:pinned");
        let planned = accepted(call(
            "environment_plan",
            json!({
                "provider":"docker","request_id":"env-entry",
                "spec":{"profile":"tofu_service","project":"demo",
                    "image":{"base":image,"name":"demo","instructions":"RUN true","context":"."},
                    "workspace":{"name":"demo","cpu":1,"memory_gib":1,"service_port":8080,"readiness_path":"/api/ready"},
                },
            }),
            None,
        ));
        let hash = planned["plan_hash"].as_str().unwrap();
        let args =
            json!({"operation_id":planned["operation_id"],"plan_hash":hash,"plan":planned["plan"]});
        let refused = call("environment_apply", args.clone(), None);
        assert!(!refused.status.success());
        assert!(!root.path().join("docker-fixture.builds").exists());

        accepted(call("environment_apply", args.clone(), Some(hash)));
        let observed = accepted(call(
            "environment_status",
            json!({"operation_id":planned["operation_id"]}),
            None,
        ));
        assert_eq!(observed["operation_id"], planned["operation_id"]);
        let wrong_hash = "0".repeat(64);
        let refused = call("environment_apply", args.clone(), Some(&wrong_hash));
        assert!(!refused.status.success());
        assert!(!root.path().join("docker-fixture.builds").exists());

        assert_eq!(
            accepted(call("environment_apply", args.clone(), Some(hash)))["phase"],
            "building"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("docker-fixture.builds")).unwrap(),
            "built\n"
        );

        let op = &planned["operation_id"];
        let actor = Actor::new(OWNER as i64, String::new(), &project).unwrap();
        let identity = json!({"Labels":{"tofu.environment.owner":actor.scope(),"tofu.environment.operation":op}});
        fs::write(
            root.path().join("docker-fixture.image-inspect.json"),
            json!([{
                "Id":format!("sha256:{}", "2".repeat(64)),"Config":identity,
            }])
            .to_string(),
        )
        .unwrap();
        let status = || accepted(call("environment_status", json!({"operation_id":op}), None));
        assert_eq!(status()["phase"], "image_ready");

        let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        let container_id = format!("{:064}", 3);
        for (name, running) in [("created", false), ("running", true)] {
            fs::write(root.path().join(format!("docker-fixture.container-{name}.json")), json!([{
                "Id": container_id, "Config":identity, "State":{"Running":running,"Status":name},
                "NetworkSettings":{"Ports":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":port.to_string()}]}},
            }]).to_string()).unwrap();
        }
        assert_eq!(
            accepted(call("environment_apply", args.clone(), Some(hash)))["phase"],
            "workspace_created"
        );
        assert_eq!(
            accepted(call("environment_apply", args, Some(hash)))["phase"],
            "activating"
        );

        probe.set_nonblocking(true).unwrap();
        let listener = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut stream = loop {
                match probe.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("native loopback readiness did not arrive: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(&stream);
            reader.read_line(&mut request).unwrap();
            assert!(request.starts_with("GET /api/ready "));
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                    break;
                }
            }
            let response = r#"{"data":{"ready":true}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
        });
        let ready = status();
        listener.join().unwrap();
        assert_eq!(ready["phase"], "ready");
        assert_eq!(ready["operation_id"], op.clone());
    });
}
