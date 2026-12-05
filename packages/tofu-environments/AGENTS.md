# Environment provider SDK

This optional distribution owns provider contracts, immutable plans, external
operation checkpoints and the Tofu tool adapter. Read README.md first.

`schemas.py` defines shared native/MCP arguments; `mcp_adapter.py` invokes the
existing services and `mcp_server.py` owns only protocol and connection cleanup.
The SDK and public providers contain no vendor hosts or credentials. Provider
side effects happen only after authorization and a successful repository CAS.
Never retry an uncertain external write. Every owner/project is explicit.
The host adapter alone imports Tofu application ports. Other modules remain
standalone; repository implementations must preserve CAS and durability.

The Linux `tofu-job-runner` binary invokes the shared
`tofu_runtime::process_supervisor`. Its file output receipts are generated from
the pinned working-directory descriptor after all job descendants are reaped.
Run `make test-environment-runner` and the root `tofu-runtime` supervisor tests.
Inspect the provider composition and storage entries in `docs/ENVIRONMENT_PROVIDERS.md`
before adding a provider or launch path. SDK initialization starts no workers or
network requests.
