//! Opt-in Docker deployment over the native environment SDK and its stdio bridge.

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use serde::Deserialize;
    use serde_json::Value;
    use tofu_environments::docker::{DockerCli, DockerProvider};
    use tofu_environments::mcp::{serve_stdio, EnvironmentCallId, McpBinding};
    use tofu_environments::repository::Actor;
    use tofu_environments::storage_repository::StorageRepository;
    use tofu_mcp::network::native::NativeNetworkBinding;
    use tofu_ops_tools::error::RpcError;
    use tofu_storage_client::{read_connection_file, StorageV2Client};

    const USAGE: &str =
        "usage: tofu-environments-mcp BINDING.json [invoke TOOL ARGS.json [--approve PLAN_HASH]]";
    // Retained Docker readiness deadline, capped by the approved operation timeout.
    const DOCKER_READINESS_DEADLINE: Duration = Duration::from_secs(5);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Deployment {
        storage_connection_file: PathBuf,
        settings_dir: PathBuf,
        project_root: PathBuf,
        docker: DockerDeployment,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DockerDeployment {
        executable: PathBuf,
        socket: PathBuf,
        operation_timeout_seconds: u64,
        output_bytes: usize,
        context_bytes: u64,
        context_files: usize,
    }

    struct Invocation {
        tool: String,
        arguments: Value,
        approval: Option<String>,
    }

    pub fn run() -> Result<(), String> {
        let args = std::env::args_os().skip(1).collect::<Vec<_>>();
        if args.as_slice() == [OsStr::new("--help")] {
            println!("{USAGE}");
            return Ok(());
        }
        if args.first().is_some_and(|arg| arg == "process-worker") {
            return tofu_runtime::process_supervisor::worker_main()
                .map_err(|problem| problem.to_string());
        }
        let (deployment, call) = match args.as_slice() {
            [deployment] => (deployment, None),
            [deployment, action, tool, arguments] if action == "invoke" => {
                (deployment, Some(read_invocation(tool, arguments, None)?))
            }
            [deployment, action, tool, arguments, approve, hash]
                if action == "invoke" && approve == "--approve" =>
            {
                (
                    deployment,
                    Some(read_invocation(tool, arguments, Some(hash))?),
                )
            }
            _ => return Err(USAGE.into()),
        };
        let config: Deployment = read_json(Path::new(deployment))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|problem| problem.to_string())?;
        runtime.block_on(async move {
            let mut binding = tokio::task::spawn_blocking(move || bind(config))
                .await
                .map_err(|_| "Cannot start the environment binding")??;
            match call {
                None => serve_stdio(binding).await,
                Some(call) => {
                    let tool = call.tool;
                    // The operator command admits exactly one invocation in this binding.
                    let call_id = EnvironmentCallId::String("operator-invoke".into());
                    if let Some(hash) = call.approval {
                        let approved_tool = tool.clone();
                        let approved_call = call_id.clone();
                        let unused = AtomicBool::new(true);
                        binding = binding.with_approval(move |_, invocation, name, arguments| {
                            Ok(invocation == &approved_call
                                && name == approved_tool
                                && arguments["plan_hash"].as_str() == Some(&hash)
                                && unused.swap(false, Ordering::AcqRel))
                        });
                    }
                    let value = tokio::task::spawn_blocking(move || {
                        binding.invoke_for_call(&call_id, &tool, &call.arguments, || false)
                    })
                    .await
                    .map_err(|_| "Environment invocation failed")?
                    .map_err(display_error)?;
                    println!(
                        "{}",
                        serde_json::to_string(&value).map_err(|problem| problem.to_string())?
                    );
                    Ok(())
                }
            }
        })
    }

    fn bind(config: Deployment) -> Result<McpBinding, String> {
        let docker = config.docker;
        if !docker.executable.is_absolute()
            || !docker.socket.is_absolute()
            || docker.operation_timeout_seconds == 0
            || docker.output_bytes == 0
            || docker.context_bytes == 0
            || docker.context_files == 0
        {
            return Err(
                "Docker binding requires absolute locations and positive provider bounds".into(),
            );
        }
        let storage = read_connection_file(&config.storage_connection_file)?;
        let owner = i64::try_from(storage.owner_id).map_err(|_| "Invalid environment owner")?;
        let tenant = storage
            .tenant_id
            .map(|id| id.to_string())
            .unwrap_or_default();
        let actor = Actor::new(owner, tenant, &config.project_root).map_err(display_error)?;
        let network_runtime = tokio::runtime::Handle::current();
        let network = NativeNetworkBinding::for_process(
            storage.owner_id,
            config.settings_dir.clone(),
            network_runtime.clone(),
            None,
        )
        .map_err(|problem| problem.to_string())?;
        let client = Arc::new(StorageV2Client::new(storage).map_err(|problem| problem.code)?);
        client.install_credential_redaction(&config.settings_dir);
        let repository = StorageRepository::register(client).map_err(display_error)?;
        let operation_timeout = Duration::from_secs(docker.operation_timeout_seconds);
        let readiness_deadline = DOCKER_READINESS_DEADLINE.min(operation_timeout);
        let exact = network.exact_client(None);
        let transport = DockerCli {
            executable: docker.executable,
            worker: std::env::current_exe().map_err(|problem| problem.to_string())?,
            socket: docker.socket,
            environment: BTreeMap::new(),
            operation_timeout,
            output_limit: docker.output_bytes,
            cancelled: Box::new(|| false),
            probe: Box::new(move |url, maximum| {
                network_runtime.block_on(async {
                    let unavailable = || {
                        RpcError::value_error("Docker readiness probe is unavailable")
                            .with_code("readiness_unavailable")
                    };
                    let mut response = exact
                        .send(url, |client| client.get(url).timeout(readiness_deadline))
                        .await
                        .map_err(|_| unavailable())?;
                    if !response.status().is_success() {
                        return Err(unavailable());
                    }
                    let mut bytes = Vec::new();
                    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
                        if chunk.len() > maximum.saturating_sub(bytes.len()) {
                            return Err(RpcError::value_error(
                                "Docker readiness response exceeds its contract",
                            )
                            .with_code("provider_protocol"));
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(bytes)
                })
            }),
        };
        let provider = DockerProvider::new(transport, docker.context_bytes, docker.context_files);
        Ok(McpBinding::new(actor, Arc::new(repository))
            .with_environments(Arc::new(provider))
            .with_cleanup(move || network.close()))
    }

    fn read_invocation(
        tool: &OsStr,
        args: &OsStr,
        approval: Option<&OsStr>,
    ) -> Result<Invocation, String> {
        let tool = tool.to_str().ok_or(USAGE)?.to_owned();
        let approval = approval
            .map(|hash| {
                hash.to_str()
                    .filter(|hash| {
                        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .map(str::to_owned)
                    .ok_or("Invalid plan hash")
            })
            .transpose()?;
        Ok(Invocation {
            tool,
            arguments: read_json(Path::new(args))?,
            approval,
        })
    }

    fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
        let bytes = fs::read(path).map_err(|problem| problem.to_string())?;
        serde_json::from_slice(&bytes).map_err(|problem| format!("Invalid JSON: {problem}"))
    }

    fn display_error(problem: RpcError) -> String {
        let code = problem.code.as_deref().unwrap_or("environment_error");
        format!("{code}: {}", problem.message)
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    let result = linux::run();
    #[cfg(not(target_os = "linux"))]
    let result: Result<(), String> = Err("The Docker environment binding requires Linux".into());
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("tofu-environments-mcp: {problem}");
            std::process::ExitCode::FAILURE
        }
    }
}
