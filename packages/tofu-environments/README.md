# tofu-environments

The optional Rust SDK drives environment providers and Linux batch execution.
The API v1 specification is in
[`spec.schema.json`](tofu_environments/spec.schema.json). Compute inputs use
[`job.schema.json`](tofu_environments/job.schema.json).

## Compose the SDK

Create an authenticated `repository::Actor` from the owner, tenant and project
directory. Bind a provider resolver implementing `service::EnvironmentProviders`.
The resolver receives the authenticated actor and resolves only providers
configured for that actor. Provider admission and status must omit credentials
and use stable evidence for every plan.

Use `storage_repository::StorageRepository::register` with the selected,
redaction-enabled `StorageV2Client` for durable checkpoints. The client must
carry the same owner and tenant as the actor. The original `tofu.environments`
manifest and keys remain readable. `repository::MemoryRepository` is available
for transient embeddings and tests.

Call `service::EnvironmentService::plan` to get an immutable preview. Display the
preview through the embedding's approval UI and pass its exact plan and digest
to `apply` with the embedding's approval callback. The callback must consume an
approval bound to this actor and invocation. Each successful `apply` advances at
most one stage. `status` observes provider state and reconciles lost write
receipts by exact operation and resource identity. It never repeats a provider write.

## MCP

An embedding passes its trusted `mcp::McpBinding` to `mcp::serve_stdio`.
The binding shares the SDK's actor, repository and provider resolvers.
The approval callback receives the actor, typed protocol call ID, tool and
validated arguments. The trusted gateway consumes a receipt bound to those
values and the active connection. Local embedding provider writes call
`invoke_for_call` with a trusted ID. MCP exposes the tool families with
configured resolvers.
The connection joins in-flight calls before running the binding's cleanup.

## Native Docker deployment

Build the optional executable on Linux. `BINDING.json` is trusted operator
configuration. It binds a manager-issued connection, the Settings directory,
a project root and one local Docker socket.

```sh
cargo build --locked --offline --bin tofu-environments-mcp
tofu-environments-mcp BINDING.json
```

```json
{
  "storage_connection_file": "/path/to/storage-connection.json",
  "settings_dir": "/path/to/data/config",
  "project_root": "/path/to/project",
  "docker": {
    "executable": "/usr/bin/docker",
    "socket": "/var/run/docker.sock",
    "operation_timeout_seconds": 900,
    "output_bytes": 1048576,
    "context_bytes": 268435456,
    "context_files": 20000
  }
}
```

The stdio connection can plan and inspect operations. To advance one stage,
the operator invokes the same tool with the displayed plan, operation ID and
plan hash in the arguments file and repeats the approved hash on the command
line. Each invocation admits one matching approval.

```sh
tofu-environments-mcp BINDING.json invoke environment_plan PLAN_INPUT.json
tofu-environments-mcp BINDING.json invoke environment_apply APPROVED_PLAN.json --approve PLAN_HASH
```

The same selected Rust storage authority serves the stdio and operator
invocations. Docker runs through the shared process worker and loopback
readiness uses the Settings-owned outbound network policy. Deployments that
provide their own gateway approval port can embed the SDK directly.

## Docker SDK

Use `docker::DockerProvider` with `docker::DockerCli` to select an explicit
local Docker socket. The embedding supplies the native process worker,
cancellation and the shared network readiness port. The provider checks the
approved build context and verifies owner and operation labels on readback.

## Linux batch execution

`tofu-job-runner SPEC.json [--workdir DIRECTORY]` reads a job specification file.
It executes the specified argv with the shared Rust process supervisor, waits
for the job's descendants to exit and prints a typed exit and output receipt.
Embeddings use `jobs::JobService` with an owned `JobProviders` resolver to
plan, submit, inspect, reconcile and cancel batch jobs. On Linux, `collect`
streams successful job outputs into the actor's project after sealing them
through the same repository. The provider owns the external execution and
supplies its exact typed reference and exit evidence.
On Linux, use `job_source::stage_job_source` to extract a local archive by its
pinned SHA-256 into batch staging. Keep its handle alive as long as the runner
needs the source path.

See the [provider contract](../../docs/ENVIRONMENT_PROVIDERS.md) for deployment
ownership and approved job limits.

Run the SDK, storage and runner suites with the existing
`make test-environment-runner` target. The
[migration ledger](../../docs/evidence/rust-migration-status-20261204/retired-test-coverage.json)
records the status of private provider adapters and Tofu host tooling.
