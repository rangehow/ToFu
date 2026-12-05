# Environment provider SDK

This optional distribution owns provider contracts, immutable plans, external
operation checkpoints and the Tofu tool adapter. Read README.md first.

The API v1 JSON schemas are in `tofu_environments/`. `src/service.rs` drives
the environment workflow with the transition functions in `tofu-ops-tools`.
`src/repository.rs` owns actor scope and the CAS port.
`src/storage_repository.rs` binds the existing operation namespace to the
host's authenticated semantic storage client.
Provider side effects happen only after exact authorization and a successful
CAS. Never retry an uncertain external write. All owners, tenants and project
roots are explicit, and no provider or credential is selected at startup.

The Linux `tofu-job-runner` binary invokes the shared
`tofu_runtime::process_supervisor`. Its file output receipts are generated from
the pinned working-directory descriptor after all job descendants are reaped.
Run `make test-environment-runner` and the root `tofu-runtime` supervisor tests.
Inspect the provider composition and storage entries in `docs/ENVIRONMENT_PROVIDERS.md`
before adding a provider or launch path. SDK initialization starts no workers or
network requests.
