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
The binding shares the SDK's actor, repository, provider resolvers and exact
approval policy. MCP exposes the tool families with configured resolvers.
The connection joins in-flight calls before running the binding's cleanup.

## Docker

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
