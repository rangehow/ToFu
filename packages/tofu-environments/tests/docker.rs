#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tofu_environments::docker::{DockerCli, DockerProvider, DockerTransport};
use tofu_environments::repository::{Actor, MemoryRepository};
use tofu_environments::service::{EnvironmentService, WriteFailure};
use tofu_ops_tools::environments::docker::DOCKER_READINESS_BODY_BYTES;
use tofu_ops_tools::error::RpcResult;

#[derive(Clone, Default)]
struct Fixture(Arc<Mutex<Daemon>>);

#[derive(Default)]
struct Daemon {
    image: Value,
    container: Value,
    builds: usize,
    creates: usize,
    starts: usize,
    ready: bool,
}

impl DockerTransport for Fixture {
    fn executable(&self) -> &Path {
        Path::new("/fixture/docker")
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }

    fn cancelled(&self) -> bool {
        false
    }

    fn run(&self, _directory: &Path, args: &[String]) -> Result<String, WriteFailure> {
        let mut daemon = self.0.lock().unwrap();
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["image", "ls", ..] => Ok(json!({
                "ID":format!("sha256:{}", "1".repeat(64)),
                "Digest":format!("sha256:{}", "1".repeat(64)),
                "Repository":"base","Tag":"pinned",
            })
            .to_string()),
            ["build", ..] => {
                daemon.builds += 1;
                let file = args[args.iter().position(|arg| *arg == "--file").unwrap() + 1];
                let recipe = std::fs::read_to_string(file).unwrap();
                assert!(recipe.starts_with(&format!("FROM sha256:{}\n", "1".repeat(64))));
                let context = Path::new(args.last().unwrap());
                assert_eq!(std::fs::read(context.join("input.txt")).unwrap(), b"owned");
                assert!(!context.join("Dockerfile").exists());
                daemon.image = json!({"Id":format!("sha256:{}", "2".repeat(64)), "Config":{"Labels":labels(&args)}});
                // The daemon applied the request but the CLI acknowledgement was lost.
                Err(WriteFailure {
                    code: "external_outcome_unknown",
                    uncertain: true,
                })
            }
            ["image", "inspect", "--", _] if !daemon.image.is_null() => {
                Ok(json!([daemon.image]).to_string())
            }
            ["create", ..] => {
                daemon.creates += 1;
                assert!(args.contains(&"127.0.0.1::8080"));
                assert_eq!(
                    args.last().unwrap().to_string(),
                    format!("sha256:{}", "2".repeat(64))
                );
                daemon.container = json!({
                    "Id":"3".repeat(64),"Config":{"Labels":labels(&args)},
                    "State":{"Running":false,"Status":"created"},
                    "NetworkSettings":{"Ports":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":"38080"}]}}
                });
                Ok(format!("{}\n", "3".repeat(64)))
            }
            ["container", "inspect", "--", _] if !daemon.container.is_null() => {
                Ok(json!([daemon.container]).to_string())
            }
            ["start", "--", id] => {
                assert_eq!(*id, "3".repeat(64));
                daemon.starts += 1;
                daemon.container["State"] = json!({"Running":true,"Status":"running"});
                Ok(id.to_string())
            }
            _ => Err(WriteFailure {
                code: "provider_unavailable",
                uncertain: false,
            }),
        }
    }

    fn readiness(&self, url: &str, maximum: usize) -> RpcResult<Vec<u8>> {
        assert_eq!(url, "http://127.0.0.1:38080/api/ready");
        assert_eq!(maximum, DOCKER_READINESS_BODY_BYTES);
        Ok(json!({"data":{"ready":self.0.lock().unwrap().ready}})
            .to_string()
            .into_bytes())
    }
}

fn labels(args: &[&str]) -> BTreeMap<String, String> {
    args.windows(2)
        .filter_map(|pair| (pair[0] == "--label").then_some(pair[1]))
        .filter_map(|label| label.split_once('='))
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

#[test]
fn provider_uses_the_approved_snapshot_and_reconciles_without_a_second_build() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("input.txt"), b"owned").unwrap();
    let actor = Actor::new(7, String::new(), root.path()).unwrap();
    let repository = MemoryRepository::default();
    let daemon = Fixture::default();
    let provider = DockerProvider::new(daemon.clone(), 4096, 10);
    let service = EnvironmentService::new(&repository, &provider);
    assert_eq!(
        service.catalog(&actor, "docker", "demo", "").unwrap()["images"][0]["reference"],
        "base:pinned"
    );
    let spec = json!({
        "profile":"tofu_service","project":"demo",
        "image":{"base":format!("sha256:{}", "1".repeat(64)), "name":"demo","instructions":"RUN true","context":"."},
        "workspace":{"name":"demo","cpu":1,"memory_gib":1,"service_port":8080},
    });
    let mut replaced_base = spec.clone();
    replaced_base["image"]["instructions"] = json!("FROM\tmutable:latest\nRUN true");
    assert_eq!(
        service
            .plan(&actor, "docker", &replaced_base, "bad-recipe")
            .unwrap_err()
            .code
            .as_deref(),
        Some("invalid_recipe")
    );
    let planned = service.plan(&actor, "docker", &spec, "local-demo").unwrap();
    let id = planned["operation_id"].as_str().unwrap();
    let digest = planned["plan_hash"].as_str().unwrap();
    let apply = || service.apply(&actor, id, digest, &planned["plan"], |_, _| Ok(true));
    assert_eq!(apply().unwrap()["phase"], "image_created");
    assert_eq!(apply().unwrap()["phase"], "uncertain");
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "image_ready");
    assert_eq!(apply().unwrap()["phase"], "workspace_created");
    assert_eq!(apply().unwrap()["phase"], "activating");
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "activating");
    daemon.0.lock().unwrap().ready = true;
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "ready");
    let state = daemon.0.lock().unwrap();
    assert_eq!((state.builds, state.creates, state.starts), (1, 1, 1));
}

#[test]
fn production_cli_uses_the_shared_process_worker_and_explicit_local_socket() {
    let root = tempfile::tempdir().unwrap();
    let transport = DockerCli {
        executable: "/bin/echo".into(),
        worker: env!("CARGO_BIN_EXE_tofu-job-runner").into(),
        socket: "/fixture/docker.sock".into(),
        environment: BTreeMap::new(),
        operation_timeout: Duration::from_secs(10),
        output_limit: 4096,
        cancelled: Box::new(|| false),
        probe: Box::new(|_, _| unreachable!()),
    };
    let output = transport
        .run(root.path(), &["image".into(), "ls".into()])
        .ok()
        .unwrap();
    assert_eq!(output.trim(), "--host unix:///fixture/docker.sock image ls");
}
