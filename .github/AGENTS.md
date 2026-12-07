# GitHub metadata and workflow guidance

## Scope

This directory owns repository automation, release workflows, and issue intake.
Runtime and deployment semantics remain with their source modules and contracts.

## Editing rules

- Keep workflow permissions least-privilege and job inputs explicit. Never
  expose repository secrets to logs, artifacts, pull-request code, or forked
  workflows.
- Preserve reproducibility: use repository-owned scripts for build logic,
  retain pinned tool/action versions, and make produced artifact names match
  the runtime defaults and release tests that consume them.
- Keep platform release streams independent where their artifact lifecycles
  differ, notably Android and desktop.
- Treat matrices, caches, concurrency, retention, and uploaded artifacts as
  bounded resource policy. Do not hide required gates behind best-effort steps.
- Issue forms collect actionable, non-secret reproduction data; they do not
  redefine support or product contracts.

## Verification

Run the Rust and frontend verification gates that own the changed workflow:
- `make ci` (formatting, Cargo lock check, package map, docs paths, contracts, and workspace tests)
- `cargo test --locked --offline -p tofu-runtime-ops` for desktop packaging and operational release tooling
- `npm run check:frontend` for frontend bundle, contract, and Node test gates

Inspect the rendered YAML diff and run the same repository script invoked by the
affected job when locally available. Scope and aggregation contracts live in
`docs/TESTING_STRATEGY.md`.
