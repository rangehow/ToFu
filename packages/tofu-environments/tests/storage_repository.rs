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
